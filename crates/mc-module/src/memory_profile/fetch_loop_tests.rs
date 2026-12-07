//! A request assembles its own chain: a loop or a chain that is too long is
//! found on that request's own path, at once, whatever its length; no read
//! waits for another pack's read, so none is left in flight once its callers
//! have left; and what a request is answered never depends on another
//! request that ran before or beside it. Every wait runs on tokio's paused
//! clock, except in the tests on a multi-thread runtime, whose deadline is
//! never reached.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::Instant;

use super::*;
use crate::memory_profile::consumer;
use crate::memory_profile::pack_fixtures::{far, stacked, stacked_tagged, Built, Fake};

const BASE: &str = "@cortexkit/memory-base";

/// How many reads are in flight and how many failures are remembered.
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

/// An answer as a request sees it, so answers of two loaders compare: the
/// chain's packs, or the refusal's code and reason.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Seen {
    Loaded(Vec<String>, bool),
    Refused(String, String),
}

fn seen(outcome: &Outcome) -> Seen {
    match outcome {
        Ok(held) => Seen::Loaded(
            held.chain
                .iter()
                .map(|package| format!("{} {}", package.env["name"], package.env["version"]))
                .collect(),
            held.profile.is_some(),
        ),
        Err(failure) => Seen::Refused(failure.code.clone(), failure.reason.clone()),
    }
}

fn refs(packs: &[&Built]) -> Vec<PackRef> {
    packs.iter().map(|pack| pack.pack.clone()).collect()
}

/// The pack `short` 1.0.0, built on `@acme/memory-<parent>` ^1.
fn on(short: &str, parent: &str) -> Built {
    stacked(short, "1.0.0", &format!("@acme/memory-{parent}"), "^1.0.0")
}

/// A ring of `n` packs: `<tag>0` extends `<tag>1`, …, the last extends
/// `<tag>0`.
fn ring(tag: &str, n: usize) -> Vec<Built> {
    (0..n)
        .map(|i| on(&format!("{tag}{i}"), &format!("{tag}{}", (i + 1) % n)))
        .collect()
}

/// The answer to a request for `pack` with `closure` on a fresh loader.
async fn alone(source: Arc<dyn PackSource>, pack: &PackRef, closure: &[PackRef]) -> Outcome {
    Arc::<Loader>::default()
        .get(source, pack, closure, far())
        .await
}

/// Serves a fake, holding each read of an archive's `ck.json` back for that
/// archive's delay first and counting those reads.
struct Delayed {
    inner: Arc<Fake>,
    delays: HashMap<String, Duration>,
    ck_reads: StdMutex<HashMap<String, usize>>,
}

impl Delayed {
    fn new(inner: Arc<Fake>, delays: HashMap<String, Duration>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            delays,
            ck_reads: StdMutex::default(),
        })
    }

    fn ck_reads(&self, pack: &Built) -> usize {
        let reads = self.ck_reads.lock().unwrap();
        reads.get(&pack.pack.archive_sha256).copied().unwrap_or(0)
    }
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
        if path == "ck.json" {
            *self
                .ck_reads
                .lock()
                .unwrap()
                .entry(archive.to_owned())
                .or_default() += 1;
            match self.delays.get(archive) {
                Some(delay) => tokio::time::sleep(*delay).await,
                None => tokio::task::yield_now().await,
            }
        }
        self.inner.member(archive, path, offset, length).await
    }
}

#[tokio::test(start_paused = true)]
async fn a_pack_that_extends_itself_is_refused_on_its_own_path_and_nothing_is_remembered() {
    let pack = on("self", "self");
    let fake = Fake::serving(&[&pack]);
    let loader: Arc<Loader> = Arc::default();
    let start = Instant::now();
    let closure = refs(&[&pack]);
    let refused = failure(loader.get(fake.clone(), &pack.pack, &closure, far()).await);
    assert_eq!(refused.code, "profile_chain_invalid");
    assert_eq!(
        refused.reason,
        "@acme/memory-self 1.0.0: the chain of packs it builds on leads back to @acme/memory-self 1.0.0"
    );
    assert!(!refused.remembered, "a fault of what the request carried");
    assert_eq!(start.elapsed(), Duration::ZERO, "refused, not waited out");
    assert_eq!(counts(&loader), (0, 0));
    // Its own part is held, so the same request again reads nothing.
    let reads = fake.read_count();
    let again = failure(loader.get(fake.clone(), &pack.pack, &closure, far()).await);
    assert_eq!(again, refused);
    assert_eq!(fake.read_count(), reads);
}

/// A ring of `n` packs, one caller per pack, all at once. A ring that fits
/// in a chain is a loop on each caller's own path; a longer one is refused
/// as too long before its fifth pack is read. Either way every caller is
/// answered at once, and nothing is left in flight or remembered.
#[tokio::test(start_paused = true)]
async fn a_ring_of_any_length_is_refused_at_once_for_every_caller() {
    for n in 1..=9 {
        let packs = ring(&format!("r{n}p"), n);
        let all: Vec<&Built> = packs.iter().collect();
        let fake = Fake::serving(&all);
        let closure = refs(&all);
        let loader: Arc<Loader> = Arc::default();
        let start = Instant::now();
        let callers: Vec<_> = packs
            .iter()
            .map(|pack| {
                let (loader, fake, closure) = (loader.clone(), fake.clone(), closure.clone());
                let pin = pack.pack.clone();
                tokio::spawn(async move { loader.get(fake, &pin, &closure, far()).await })
            })
            .collect();
        for (i, caller) in callers.into_iter().enumerate() {
            let refused = failure(caller.await.unwrap());
            assert_eq!(refused.code, "profile_chain_invalid", "ring of {n}");
            let root = &packs[i].id().name;
            let innermost = refused.reason.rsplit(": ").next().unwrap().to_owned();
            if n <= super::super::load::MAX_LAYERS {
                assert_eq!(
                    innermost,
                    format!("the chain of packs it builds on leads back to {root} 1.0.0"),
                    "ring of {n}"
                );
            } else {
                assert_eq!(
                    innermost, "the chain of packs it extends is longer than 4",
                    "ring of {n}"
                );
            }
        }
        assert_eq!(start.elapsed(), Duration::ZERO, "ring of {n}");
        assert_eq!(counts(&loader), (0, 0), "ring of {n}");
        // The fifth pack of a walk is never read: each pack's own part is
        // read once, by its own caller's walk or another's.
        assert_eq!(fake.reads_of("ck.json").len(), n, "ring of {n}");
    }
}

/// The ring of six from one caller per pack, the last pack's `ck.json`
/// read 100 ms slower than the others, and the ring of five alike: every
/// caller is answered as it would be alone, and an hour later nothing is
/// in flight and a new caller is answered at once.
#[tokio::test(start_paused = true)]
async fn a_ring_with_its_last_read_delayed_is_answered_as_alone() {
    for n in [5, 6] {
        let packs = ring(&format!("d{n}p"), n);
        let all: Vec<&Built> = packs.iter().collect();
        let delays = HashMap::from([(
            packs[n - 1].pack.archive_sha256.clone(),
            Duration::from_millis(100),
        )]);
        let source = Delayed::new(Fake::serving(&all), delays);
        let closure = refs(&all);
        let loader: Arc<Loader> = Arc::default();
        let callers: Vec<_> = packs
            .iter()
            .map(|pack| {
                let (loader, source, closure) = (loader.clone(), source.clone(), closure.clone());
                let pin = pack.pack.clone();
                tokio::spawn(async move {
                    let deadline = Instant::now() + consumer::LOAD_BOUND;
                    loader.get(source, &pin, &closure, deadline).await
                })
            })
            .collect();
        for (pack, caller) in packs.iter().zip(callers) {
            let got = caller.await.unwrap();
            let expected = alone(source.clone(), &pack.pack, &closure).await;
            assert_eq!(seen(&got), seen(&expected), "ring of {n}");
            assert_ne!(failure(got).code, "loading", "ring of {n}");
        }
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(counts(&loader), (0, 0), "ring of {n}");
        let start = Instant::now();
        let again = failure(
            loader
                .get(source.clone(), &packs[0].pack, &closure, far())
                .await,
        );
        assert_eq!(again.code, "profile_chain_invalid");
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}

/// The ring of six from two check requests at once, rooted at its first
/// and fourth packs, each carrying all six: both are refused at once as too
/// long, and nothing stays in flight.
#[tokio::test(start_paused = true)]
async fn a_ring_of_six_from_two_check_requests_is_refused_at_once() {
    let packs = ring("two", 6);
    let all: Vec<&Built> = packs.iter().collect();
    let fake = Fake::serving(&all);
    let loader: Arc<Loader> = Arc::default();
    let request = |root: usize| {
        let packages: Vec<Value> = packs
            .iter()
            .enumerate()
            .map(|(i, pack)| package(&pack.pack, i == root))
            .collect();
        json!({"plan_id": "p", "packages": packages})
    };
    let start = Instant::now();
    let (first, second) = tokio::join!(
        consumer::answer(&loader, fake.clone(), consumer::CHECK, request(0)),
        consumer::answer(&loader, fake.clone(), consumer::CHECK, request(3)),
    );
    for answer in [first.unwrap(), second.unwrap()] {
        assert_eq!(answer["ok"], false, "{answer}");
        for refusal in answer["refusals"].as_array().unwrap() {
            let reason = refusal["reason"].as_str().unwrap();
            assert!(
                reason.ends_with("the chain of packs it extends is longer than 4"),
                "{reason}"
            );
        }
    }
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(counts(&loader), (0, 0));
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

/// Two packs sharing a parent, and a chain at the layer limit from every
/// root at once or a few milliseconds apart in either order, all load.
#[tokio::test(start_paused = true)]
async fn shared_parents_and_chains_at_the_layer_limit_are_not_loops() {
    let p = stacked("sp", "1.0.0", BASE, "");
    let m = on("sm", "sp");
    let l = on("sl", "sm");
    let lb = on("slb", "sm");
    let all = [&p, &m, &l, &lb];
    let fake = Fake::serving(&all);
    let closure = refs(&all);
    let loader: Arc<Loader> = Arc::default();
    let (first, second) = tokio::join!(
        loader.get(fake.clone(), &l.pack, &closure, far()),
        loader.get(fake.clone(), &lb.pack, &closure, far()),
    );
    assert_eq!(first.unwrap().chain.len(), 4);
    assert_eq!(second.unwrap().chain.len(), 4);

    // The base pack and three read packs: four layers.
    let c3 = stacked("c3", "1.0.0", BASE, "");
    let c2 = on("c2", "c3");
    let c1 = on("c1", "c2");
    let chain = [&c1, &c2, &c3];
    let closure = refs(&chain);
    for gaps in [[0, 0, 0], [0, 5, 10], [10, 5, 0]] {
        let fake = Fake::serving(&chain);
        let loader: Arc<Loader> = Arc::default();
        let callers: Vec<_> = chain
            .iter()
            .zip(gaps)
            .map(|(pack, gap)| {
                let (loader, fake, closure) = (loader.clone(), fake.clone(), closure.clone());
                let pin = pack.pack.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(gap)).await;
                    loader.get(fake, &pin, &closure, far()).await
                })
            })
            .collect();
        for caller in callers {
            assert!(caller.await.unwrap().is_ok(), "{gaps:?}");
        }
        assert_eq!(counts(&loader), (0, 0), "{gaps:?}");
    }
}

/// A failure that depends on what a request carried (its parents, the
/// path it took to a pack, the archive its pin names) is answered to that
/// request only: a request within the minute that carries other packs is
/// answered as on a fresh loader, and reads no own part already held.
#[tokio::test(start_paused = true)]
async fn a_failure_that_depends_on_the_request_reaches_no_other_request() {
    struct Case<'a> {
        label: &'a str,
        first: (&'a Built, Vec<&'a Built>),
        second: (&'a Built, Vec<&'a Built>),
        all: Vec<&'a Built>,
    }
    // A loop: A 1.0.0 extends B, B extends A ^1; then B with A 1.1.0,
    // which extends the base pack.
    let a10 = on("la", "lb");
    let a11 = stacked("la", "1.1.0", BASE, "");
    let b = on("lb", "la");
    // The chain length: D1 of a chain of six, then D4 alone, whose own
    // chain has three layers.
    let d5 = stacked("d5", "1.0.0", BASE, "");
    let d4 = on("d4", "d5");
    let d3 = on("d3", "d4");
    let d2 = on("d2", "d3");
    let d1 = on("d1", "d2");
    // A check of the merged chain: P 1.1.0 uses C's category tag.
    let p10 = stacked("mp", "1.0.0", BASE, "");
    let p11 = stacked_tagged("mp", "1.1.0", BASE, "", "MC_RULES");
    let c = on("mc", "mp");
    // The archive: a pin naming an archive Entorhinal does not hold.
    let good = stacked("arch", "1.0.0", BASE, "");
    let mut wrong = good.clone();
    wrong.pack.archive_sha256 = "e".repeat(64);
    let cases = [
        Case {
            label: "loop",
            first: (&a10, vec![&a10, &b]),
            second: (&b, vec![&b, &a11]),
            all: vec![&a10, &a11, &b],
        },
        Case {
            label: "chain length",
            first: (&d1, vec![&d1, &d2, &d3, &d4, &d5]),
            second: (&d4, vec![&d4, &d5]),
            all: vec![&d1, &d2, &d3, &d4, &d5],
        },
        Case {
            label: "merged chain",
            first: (&c, vec![&c, &p11]),
            second: (&c, vec![&c, &p10]),
            all: vec![&c, &p10, &p11],
        },
        Case {
            label: "archive",
            first: (&wrong, vec![&wrong]),
            second: (&good, vec![&good]),
            all: vec![&good],
        },
    ];
    for case in cases {
        let source = Delayed::new(Fake::serving(&case.all), HashMap::new());
        let expected = alone(source.clone(), &case.second.0.pack, &refs(&case.second.1)).await;
        assert!(expected.is_ok(), "{}: {expected:?}", case.label);
        let loader: Arc<Loader> = Arc::default();
        let first = loader
            .get(
                source.clone(),
                &case.first.0.pack,
                &refs(&case.first.1),
                far(),
            )
            .await;
        assert!(first.is_err(), "{}", case.label);
        tokio::time::sleep(Duration::from_secs(10)).await;
        let reads = source.ck_reads(case.second.0);
        let second = loader
            .get(
                source.clone(),
                &case.second.0.pack,
                &refs(&case.second.1),
                far(),
            )
            .await;
        assert_eq!(seen(&second), seen(&expected), "{}", case.label);
        if case.label != "archive" {
            assert_eq!(
                source.ck_reads(case.second.0),
                reads,
                "{}: its own part was held",
                case.label
            );
        }
    }
}

/// A chain too long is refused before the pack past the limit is read.
#[tokio::test(start_paused = true)]
async fn a_chain_too_long_is_refused_before_the_pack_past_the_limit_is_read() {
    let e5 = stacked("e5", "1.0.0", BASE, "");
    let e4 = on("e4", "e5");
    let e3 = on("e3", "e4");
    let e2 = on("e2", "e3");
    let e1 = on("e1", "e2");
    let all = [&e1, &e2, &e3, &e4, &e5];
    let source = Delayed::new(Fake::serving(&all), HashMap::new());
    let refused = failure(
        Arc::<Loader>::default()
            .get(source.clone(), &e1.pack, &refs(&all), far())
            .await,
    );
    assert_eq!(refused.code, "profile_chain_invalid");
    assert!(
        refused
            .reason
            .ends_with("@acme/memory-e4 1.0.0: the chain of packs it extends is longer than 4"),
        "{}",
        refused.reason
    );
    assert_eq!(source.ck_reads(&e5), 0, "the fifth pack is never read");
}

/// Through the catalog consumer: a check that carries a loop (X 1.1.0 on Y,
/// Y on X ^1) leaves nothing that changes the next check, which carries
/// X 1.0.0 in its place: that one is answered as on a fresh loader.
#[tokio::test(start_paused = true)]
async fn a_check_carrying_a_loop_changes_nothing_for_the_next_check() {
    let x11 = stacked("x", "1.1.0", "@acme/memory-y", "^1.0.0");
    let x10 = stacked("x", "1.0.0", BASE, "");
    let y = on("y", "x");
    let w = on("w", "y");
    let fake = Fake::serving(&[&x11, &x10, &y, &w]);
    let check = |packages: Vec<Value>| json!({"plan_id": "p", "packages": packages});
    let first = check(vec![package(&x11.pack, true), package(&y.pack, false)]);
    let second = check(vec![
        package(&w.pack, true),
        package(&y.pack, false),
        package(&x10.pack, false),
    ]);
    let alone = consumer::answer(
        &Arc::default(),
        fake.clone(),
        consumer::CHECK,
        second.clone(),
    )
    .await
    .unwrap();
    assert_eq!(alone["ok"], true, "{alone}");
    let loader: Arc<Loader> = Arc::default();
    let one = consumer::answer(&loader, fake.clone(), consumer::CHECK, first)
        .await
        .unwrap();
    assert_eq!(one["ok"], false, "{one}");
    let two = consumer::answer(&loader, fake.clone(), consumer::CHECK, second)
        .await
        .unwrap();
    assert_eq!(two, alone);
}

/// splitmix64: a fixed sequence of numbers, so each run checks the same
/// cases.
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

/// Packs of up to `most` names, some with a second version, each built on
/// the base pack or on any of the names (itself included), and pins that
/// name an archive Entorhinal does not hold.
fn random_packs(numbers: &mut Numbers, tag: &str, most: u64) -> (Vec<Built>, Vec<Built>) {
    let count = 1 + numbers.below(most) as usize;
    let mut served = Vec::new();
    for i in 0..count {
        let versions = if numbers.below(3) == 0 { 2 } else { 1 };
        for v in 0..versions {
            let parent = numbers.below(count as u64 + 1) as usize;
            let short = format!("{tag}n{i}");
            let version = format!("1.{v}.0");
            served.push(if parent == count {
                stacked(&short, &version, BASE, "")
            } else {
                stacked(
                    &short,
                    &version,
                    &format!("@acme/memory-{tag}n{parent}"),
                    "^1.0.0",
                )
            });
        }
    }
    let mut unheld = Vec::new();
    for pack in &served {
        if numbers.below(4) == 0 {
            let mut pin = pack.clone();
            pin.pack.archive_sha256 = format!("{:064x}", numbers.below(u64::MAX));
            unheld.push(pin);
        }
    }
    (served, unheld)
}

/// A request: a pack and the packs it was sent with, a random part of all
/// pins in a random order, its own pin included.
fn random_request(numbers: &mut Numbers, pins: &[PackRef]) -> (PackRef, Vec<PackRef>) {
    let root = pins[numbers.below(pins.len() as u64) as usize].clone();
    let mut closure: Vec<PackRef> = pins
        .iter()
        .filter(|pin| **pin == root || numbers.below(3) != 0)
        .cloned()
        .collect();
    for i in (1..closure.len()).rev() {
        closure.swap(i, numbers.below(i as u64 + 1) as usize);
    }
    (root, closure)
}

/// For random sets of packs and requests, every request is answered
/// exactly as the same request alone on a fresh loader, whatever other
/// requests ran before or beside it: other closures naming the same packs
/// with other parents, callers that left, failures remembered.
#[tokio::test(start_paused = true)]
async fn a_request_is_answered_as_it_would_be_alone() {
    let mut numbers = Numbers(1207);
    for case in 0..120 {
        let (served, unheld) = random_packs(&mut numbers, &format!("g{case}"), 6);
        let fake = Fake::serving(&served.iter().collect::<Vec<_>>());
        *fake.delay.lock().unwrap() = Duration::from_millis(numbers.below(3) * 5);
        let pins: Vec<PackRef> = served
            .iter()
            .chain(&unheld)
            .map(|pack| pack.pack.clone())
            .collect();
        let loader: Arc<Loader> = Arc::default();
        let mut callers = Vec::new();
        for _ in 0..1 + numbers.below(6) {
            let (root, closure) = random_request(&mut numbers, &pins);
            let leaves = numbers.below(4) == 0;
            let arrives = Duration::from_millis(5 * numbers.below(4));
            let (loader, fake) = (loader.clone(), fake.clone());
            let (pin, sent) = (root.clone(), closure.clone());
            let task = tokio::spawn(async move {
                tokio::time::sleep(arrives).await;
                loader.get(fake, &pin, &sent, far()).await
            });
            if leaves {
                // This caller stops waiting part-way through.
                tokio::time::sleep(Duration::from_millis(numbers.below(15))).await;
                task.abort();
            } else {
                callers.push((root, closure, task));
            }
        }
        for (root, closure, task) in callers {
            let got = task.await.unwrap();
            let expected = alone(fake.clone(), &root, &closure).await;
            assert_eq!(seen(&got), seen(&expected), "case {case}: {}", root.id.name);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(counts(&loader).0, 0, "case {case}: nothing in flight");
    }
}

/// Graphs larger than a chain may be, with callers on four threads, some
/// stopping part-way through: no answer is `loading`, every answer that
/// arrives is the answer alone, and nothing is left in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_four_threads_with_callers_leaving_every_answer_is_the_answer_alone() {
    let mut numbers = Numbers(4096);
    for case in 0..400 {
        let (served, unheld) = random_packs(&mut numbers, &format!("t{case}"), 7);
        let fake = Fake::serving(&served.iter().collect::<Vec<_>>());
        let pins: Vec<PackRef> = served
            .iter()
            .chain(&unheld)
            .map(|pack| pack.pack.clone())
            .collect();
        let loader: Arc<Loader> = Arc::default();
        let mut callers = Vec::new();
        let mut leaving = Vec::new();
        for _ in 0..1 + numbers.below(5) {
            let (root, closure) = random_request(&mut numbers, &pins);
            let (loader, fake) = (loader.clone(), fake.clone());
            let (pin, sent) = (root.clone(), closure.clone());
            let task = tokio::spawn(async move { loader.get(fake, &pin, &sent, far()).await });
            if numbers.below(3) == 0 {
                leaving.push((task, numbers.below(4)));
            } else {
                callers.push((root, closure, task));
            }
        }
        for (task, yields) in leaving {
            for _ in 0..yields {
                tokio::task::yield_now().await;
            }
            task.abort();
        }
        for (root, closure, task) in callers {
            let got = task.await.unwrap();
            let expected = alone(fake.clone(), &root, &closure).await;
            assert_eq!(seen(&got), seen(&expected), "case {case}: {}", root.id.name);
        }
        // A read whose callers all left ends at its next look; nothing here
        // keeps one going.
        let mut looks = 0;
        while counts(&loader).0 != 0 {
            looks += 1;
            assert!(looks < 10_000, "case {case}: a read stayed in flight");
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_micros(100)).await;
        }
    }
}

/// A pack that extends itself, and a pair that extend each other, with two
/// callers released at once on four threads: every caller gets the loop
/// refusal, and nothing is left in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_four_threads_loops_released_at_once_are_refused() {
    for run in 0..100 {
        let tag = format!("m{run}");
        let me = on(&format!("{tag}self"), &format!("{tag}self"));
        let a = on(&format!("{tag}a"), &format!("{tag}b"));
        let b = on(&format!("{tag}b"), &format!("{tag}a"));
        let fake = Fake::serving(&[&me, &a, &b]);
        for roots in [vec![&me, &me], vec![&a, &b], vec![&a]] {
            let closure = refs(&[&me, &a, &b]);
            let loader: Arc<Loader> = Arc::default();
            let barrier = Arc::new(tokio::sync::Barrier::new(roots.len()));
            let callers: Vec<_> = roots
                .iter()
                .map(|pack| {
                    let (loader, fake, closure, barrier) = (
                        loader.clone(),
                        fake.clone(),
                        closure.clone(),
                        barrier.clone(),
                    );
                    let pin = pack.pack.clone();
                    tokio::spawn(async move {
                        barrier.wait().await;
                        loader.get(fake, &pin, &closure, far()).await
                    })
                })
                .collect();
            for caller in callers {
                let refused = failure(caller.await.unwrap());
                assert_eq!(refused.code, "profile_chain_invalid", "run {run}");
                assert!(
                    refused.reason.contains("leads back to"),
                    "{}",
                    refused.reason
                );
            }
            assert_eq!(counts(&loader), (0, 0), "run {run}");
        }
    }
}
