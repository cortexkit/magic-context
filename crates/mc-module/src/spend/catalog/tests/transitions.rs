use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use fusiform_protocol::{catalog_trust_path, CatalogTrustFormat, CatalogTrustState};
use tokio::task::JoinHandle;

use super::*;

const OLD: &str = "00000000000000000000000000000001";
const STOP: &str = "00000000000000000000000000000002";
const NEW: &str = "00000000000000000000000000000003";

pub(super) fn temp_store() -> (tempfile::TempDir, latch::McDb) {
    let scratch = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let dir = tempfile::tempdir_in(scratch).unwrap();
    let db = dir.path().join("mc.db");
    drop(crate::context_db::ContextDb::create_for_tests(&db).unwrap());
    (dir, latch::McDb(db))
}

fn trust(state: CatalogTrustState, id: &str) -> CatalogTrust {
    CatalogTrust {
        format: CatalogTrustFormat::V1,
        state,
        id: id.into(),
        since_ms: 100,
        key_list_seq: 2,
        reason: String::new(),
    }
}

fn verified(id: &str) -> CatalogTrust {
    trust(CatalogTrustState::Verified, id)
}

fn withdrawn() -> CatalogTrust {
    trust(CatalogTrustState::Withdrawn, STOP)
}

fn write(path: &Path, trust: &CatalogTrust) {
    crate::private_permissions::write_file_atomic(path, &serde_json::to_vec(trust).unwrap())
        .unwrap();
}

fn status_with(version: u64, trust: &CatalogTrust) -> Value {
    json!({"rates_version": version, "trust": trust})
}

fn rates_with(id: Option<&str>, units: u64) -> Value {
    let mut reply = rates(priced(units, "USD"));
    reply["models"]["voyage/voyage-4"]["rate.input"] = priced(units, "USD");
    if let Some(id) = id {
        reply["trust_id"] = json!(id);
    }
    reply
}

async fn refresh(cache: &Catalog, version: u64, file: &CatalogTrust, units: u64) {
    let route = Script::new([
        ("catalog.status", Some(status_with(version, file))),
        ("catalog.get", Some(rates_with(Some(&file.id), units))),
    ]);
    cache.refresh(&route).await;
    route.assert_finished();
}

async fn status_only(cache: &Catalog, reply: Option<Value>) {
    let route = Script::new([("catalog.status", reply)]);
    cache.refresh(&route).await;
    route.assert_finished();
}

async fn probe_legacy(cache: &Catalog) -> Script {
    let route = Script::new([
        ("catalog.status", Some(status(2, 2))),
        ("catalog.get", Some(rates_with(None, 50_000_000))),
    ]);
    cache.refresh(&route).await;
    route
}

async fn assert_sends(reporter: &Reporter, expected: &[u64]) {
    let mut budget = tracker(reporter, expected.iter().map(|_| Answer::Reply(ALLOW)));
    for (n, &amount) in expected.iter().enumerate() {
        voyage_rerank(reporter).await;
        assert_eq!(
            budget.try_recv().unwrap()["params"]["est_cost_nanos"],
            amount,
            "send {n}"
        );
    }
}

async fn sends(
    reporter: &Reporter,
    budget: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    amount: u64,
) {
    voyage_rerank(reporter).await;
    assert_eq!(
        budget.try_recv().unwrap()["params"]["est_cost_nanos"],
        amount
    );
}

async fn load(path: &Path, store: &impl LatchStore) -> Reporter {
    let reporter = Reporter::default();
    let cache = &reporter.0.catalog;
    cache.0.path.set(Some(path.into())).unwrap();
    cache.load_latch(store).await;
    reporter
}

async fn until(predicate: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("catalog state did not settle");
}

async fn start(path: &Path, store: impl LatchStore + 'static) -> (Reporter, JoinHandle<()>) {
    let reporter = Reporter::default();
    let cache = reporter.0.catalog.clone();
    cache.0.path.set(Some(path.into())).unwrap();
    let task = tokio::spawn(async move { cache.persist(&store).await });
    until(|| reporter.0.catalog.state().loaded).await;
    (reporter, task)
}

async fn stop(task: JoinHandle<()>) {
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

async fn expire_check(cache: &Catalog) {
    let last = cache.state().last_check;
    if let Some(last) = last {
        tokio::time::sleep_until(last + TRUST_INTERVAL).await;
    }
}

#[tokio::test]
async fn withdrawn_file_drops_held_prices_and_logs_once() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    write(&path, &verified(OLD));
    let (reporter, persist) = start(&path, latch::McDb(store.0.clone())).await;
    let cache = &reporter.0.catalog;
    refresh(cache, 1, &verified(OLD), 50_000_000).await;
    let mut budget = tracker(
        &reporter,
        [
            Answer::Reply(ALLOW),
            Answer::Reply(ALLOW),
            Answer::Reply(ALLOW),
            Answer::Reply(ALLOW),
        ],
    );
    sends(&reporter, &mut budget, 150).await;
    let capture = crate::test_log::capture();
    write(&path, &withdrawn());
    expire_check(cache).await;
    sends(&reporter, &mut budget, 180).await;
    sends(&reporter, &mut budget, 180).await;
    voyage_send(
        &reporter,
        Retrieval::Embedding {
            inputs: &["query".into(), "doc".into()],
            background: false,
        },
    )
    .await;
    let embedding = budget.try_recv().unwrap();
    assert_eq!(embedding["params"]["kind"], "embedding");
    assert_eq!(embedding["params"]["est_cost_nanos"], 180);
    assert!(cache.state().prices.is_none());
    assert_eq!(
        capture.count("stopped using Voyage prices because Model Catalog was withdrawn"),
        1
    );
    until(|| cache.state().saved).await;
    assert_eq!(
        store.load().await.unwrap().unwrap().held_id.as_deref(),
        Some(OLD)
    );
    stop(persist).await;
}

#[tokio::test]
async fn missing_file_and_silent_status_hide_but_keep_the_verified_price() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    write(&path, &verified(OLD));
    let reporter = load(&path, &store).await;
    let cache = &reporter.0.catalog;
    refresh(cache, 1, &verified(OLD), 50_000_000).await;
    let mut budget = tracker(
        &reporter,
        [
            Answer::Reply(ALLOW),
            Answer::Reply(ALLOW),
            Answer::Reply(ALLOW),
        ],
    );
    sends(&reporter, &mut budget, 150).await;
    std::fs::remove_file(&path).unwrap();
    expire_check(cache).await;
    status_only(cache, None).await;
    sends(&reporter, &mut budget, 180).await;
    assert!(cache.state().prices.is_some());
    assert!(cache.state().withdrawal.is_none());
    status_only(cache, Some(status_with(1, &verified(OLD)))).await;
    sends(&reporter, &mut budget, 150).await;
}

#[tokio::test]
async fn readable_file_keeps_cached_prices_during_get_outage() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    write(&path, &verified(OLD));
    let reporter = load(&path, &store).await;
    let cache = &reporter.0.catalog;
    refresh(cache, 1, &verified(OLD), 50_000_000).await;
    let route = Script::new([
        ("catalog.status", Some(status_with(2, &verified(OLD)))),
        ("catalog.get", Some(json!({"code": "unavailable"}))),
    ]);
    cache.refresh(&route).await;
    route.assert_finished();
    assert_sends(&reporter, &[150]).await;
}

struct ChangeDuringGet {
    path: PathBuf,
    trust: Option<CatalogTrust>,
    route: Script,
}

#[async_trait::async_trait]
impl Route for ChangeDuringGet {
    async fn read(&self, body: Vec<u8>, timeout: Duration) -> Result<Vec<u8>, ReadFailure> {
        if serde_json::from_slice::<Value>(&body).unwrap()["name"] == "catalog.get" {
            if let Some(trust) = &self.trust {
                write(&self.path, trust);
            } else {
                std::fs::remove_file(&self.path).unwrap();
            }
        }
        self.route.read(body, timeout).await
    }
}

#[tokio::test]
async fn file_id_change_between_status_and_get_discards_data() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    write(&path, &verified(OLD));
    let reporter = load(&path, &store).await;
    let cache = &reporter.0.catalog;
    let route = ChangeDuringGet {
        path: path.clone(),
        trust: Some(verified(NEW)),
        route: Script::new([
            ("catalog.status", Some(status_with(1, &verified(OLD)))),
            ("catalog.get", Some(rates_with(Some(OLD), 50_000_000))),
        ]),
    };
    cache.refresh(&route).await;
    route.route.assert_finished();
    assert_sends(&reporter, &[180]).await;
    assert!(cache.state().prices.is_none());
}

#[tokio::test]
async fn changed_verified_id_drops_copy_and_wakes_refresh_without_delaying_send() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    write(&path, &verified(OLD));
    let reporter = load(&path, &store).await;
    let cache = &reporter.0.catalog;
    refresh(cache, 1, &verified(OLD), 50_000_000).await;
    cache.0.refresh.notified().await; // Consume the startup wake.
    write(&path, &verified(NEW));
    expire_check(cache).await;
    assert_sends(&reporter, &[180]).await;
    assert!(cache.state().prices.is_none());
    tokio::time::timeout(Duration::from_millis(100), cache.0.refresh.notified())
        .await
        .expect("the refresh loop was not woken");
}

#[tokio::test]
async fn missing_file_and_get_refusal_stay_withdrawn_across_restart() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    let (reporter, persist) = start(&path, latch::McDb(store.0.clone())).await;
    let cache = &reporter.0.catalog;
    let route = Script::new([
        ("catalog.status", Some(status(1, 1))),
        (
            "catalog.get",
            Some(json!({"error": {"code": CODE_CATALOG_WITHDRAWN}})),
        ),
    ]);
    cache.refresh(&route).await;
    route.assert_finished();
    assert_sends(&reporter, &[180]).await;
    until(|| cache.state().saved).await;
    assert!(
        store.load().await.unwrap().is_some(),
        "an id-less refusal must be durable"
    );
    stop(persist).await;
    drop(reporter);

    let restarted = load(&path, &store).await;
    let route = probe_legacy(&restarted.0.catalog).await;
    assert_sends(&restarted, &[180]).await;
    assert_eq!(
        route.0.lock().unwrap().len(),
        1,
        "withdrawal must suppress catalog.get"
    );
}

#[tokio::test]
async fn get_refusal_after_file_vanishes_stays_withdrawn_across_restart() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    write(&path, &verified(OLD));
    let (reporter, persist) = start(&path, latch::McDb(store.0.clone())).await;
    let cache = &reporter.0.catalog;
    refresh(cache, 1, &verified(OLD), 50_000_000).await;
    let route = ChangeDuringGet {
        path: path.clone(),
        trust: None,
        route: Script::new([
            ("catalog.status", Some(status_with(2, &verified(OLD)))),
            (
                "catalog.get",
                Some(json!({"code": CODE_CATALOG_WITHDRAWN, "detail": {"trust": withdrawn()}})),
            ),
        ]),
    };
    cache.refresh(&route).await;
    route.route.assert_finished();
    assert_sends(&reporter, &[180]).await;
    until(|| cache.state().saved).await;
    assert_eq!(
        store.load().await.unwrap().unwrap().held_id.as_deref(),
        Some(OLD)
    );
    stop(persist).await;
    drop(reporter);

    let restarted = load(&path, &store).await;
    let route = probe_legacy(&restarted.0.catalog).await;
    assert_sends(&restarted, &[180]).await;
    assert_eq!(
        route.0.lock().unwrap().len(),
        1,
        "withdrawal must suppress catalog.get"
    );
}

#[tokio::test]
async fn withdrawn_status_is_persisted_even_without_a_trust_file() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    let (reporter, persist) = start(&path, latch::McDb(store.0.clone())).await;
    let cache = &reporter.0.catalog;
    status_only(cache, Some(status_with(1, &withdrawn()))).await;
    assert_sends(&reporter, &[180]).await;
    until(|| cache.state().saved).await;
    assert_eq!(
        store.load().await.unwrap().unwrap().id.as_deref(),
        Some(STOP)
    );
    stop(persist).await;
}

#[tokio::test]
async fn withdrawn_file_vanishing_between_reads_cannot_restore_prices_even_after_restart() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    write(&path, &verified(OLD));
    let (reporter, persist) = start(&path, latch::McDb(store.0.clone())).await;
    let cache = &reporter.0.catalog;
    refresh(cache, 1, &verified(OLD), 50_000_000).await;
    let mut budget = tracker(&reporter, [Answer::Reply(ALLOW), Answer::Reply(ALLOW)]);
    write(&path, &withdrawn());
    expire_check(cache).await;
    sends(&reporter, &mut budget, 180).await;
    std::fs::remove_file(&path).unwrap();
    expire_check(cache).await;
    status_only(cache, Some(status(2, 2))).await;
    sends(&reporter, &mut budget, 180).await;
    until(|| cache.state().saved).await;
    stop(persist).await;
    drop(reporter);

    let restarted = load(&path, &store).await;
    let route = probe_legacy(&restarted.0.catalog).await;
    assert_sends(&restarted, &[180]).await;
    assert_eq!(
        route.0.lock().unwrap().len(),
        1,
        "withdrawal must suppress catalog.get"
    );
}

/// Holds one kind of write until the test releases it: storing a withdrawal,
/// or removing it after a recovery.
struct HeldSave {
    db: latch::McDb,
    hold_removal: bool,
    fail_once: AtomicBool,
    finished: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl LatchStore for HeldSave {
    async fn load(&self) -> Result<Option<Withdrawal>, ()> {
        self.db.load().await
    }

    async fn save(&self, record: Option<Withdrawal>) -> Result<(), ()> {
        if record.is_none() == self.hold_removal {
            if self.fail_once.swap(false, Ordering::Relaxed) {
                return Err(());
            }
            self.entered.notify_one();
            self.release.notified().await;
        }
        let saved = self.db.save(record).await;
        self.finished.fetch_add(1, Ordering::Relaxed);
        saved
    }
}

#[tokio::test]
async fn recovery_waits_for_the_save_and_requires_a_new_permitted_id() {
    let (dir, db) = temp_store();
    let path = catalog_trust_path(dir.path());
    write(&path, &verified(OLD));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (reporter, persist) = start(
        &path,
        HeldSave {
            db: latch::McDb(db.0.clone()),
            hold_removal: false,
            fail_once: AtomicBool::new(true),
            finished: Arc::default(),
            entered: entered.clone(),
            release: release.clone(),
        },
    )
    .await;
    let cache = &reporter.0.catalog;
    refresh(cache, 1, &verified(OLD), 50_000_000).await;
    let mut budget = tracker(&reporter, (0..5).map(|_| Answer::Reply(ALLOW)));
    let capture = crate::test_log::capture();
    write(&path, &withdrawn());
    expire_check(cache).await;
    sends(&reporter, &mut budget, 180).await;
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    expire_check(cache).await;
    status_only(cache, Some(status_with(1, &verified(OLD)))).await;
    sends(&reporter, &mut budget, 180).await;
    status_only(cache, Some(status_with(1, &verified(NEW)))).await;
    sends(&reporter, &mut budget, 180).await;
    assert!(
        cache.state().recovery.is_none(),
        "do not start recovery before the withdrawal is saved"
    );
    release.notify_one();
    until(|| cache.state().saved).await;
    // Neither the holder's old id nor the withdrawal's own id releases it.
    status_only(cache, Some(status_with(1, &verified(OLD)))).await;
    {
        let state = cache.state();
        assert!(
            state.withdrawal.is_some() && state.recovery.is_none(),
            "the old price holder's id must not release the withdrawal"
        );
    }
    status_only(cache, Some(status_with(1, &verified(STOP)))).await;
    {
        let state = cache.state();
        assert!(
            state.withdrawal.is_some() && state.recovery.is_none(),
            "the withdrawal's own id must not release the withdrawal"
        );
    }
    sends(&reporter, &mut budget, 180).await;
    status_only(cache, Some(status_with(1, &verified(NEW)))).await;
    until(|| cache.state().withdrawal.is_none()).await;
    assert!(db.load().await.unwrap().is_none());
    refresh(cache, 1, &verified(NEW), 70_000_000).await;
    sends(&reporter, &mut budget, 210).await;
    assert_eq!(
        capture.count("using Voyage prices again after Model Catalog recovery"),
        1
    );
    assert_eq!(
        capture.count("cannot save the Model Catalog withdrawal state"),
        1
    );
    stop(persist).await;
}

#[tokio::test]
async fn a_withdrawal_during_the_recovery_write_is_stored_again() {
    let (dir, db) = temp_store();
    let path = catalog_trust_path(dir.path());
    db.save(Some(Withdrawal {
        id: Some(STOP.into()),
        held_id: Some(OLD.into()),
        seen_at_ms: 100,
    }))
    .await
    .unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let finished = Arc::new(AtomicUsize::new(0));
    let (reporter, persist) = start(
        &path,
        HeldSave {
            db: latch::McDb(db.0.clone()),
            hold_removal: true,
            fail_once: AtomicBool::new(false),
            finished: finished.clone(),
            entered: entered.clone(),
            release: release.clone(),
        },
    )
    .await;
    let cache = &reporter.0.catalog;
    status_only(cache, Some(status_with(1, &verified(NEW)))).await;
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    status_only(cache, Some(json!({"code": CODE_CATALOG_WITHDRAWN}))).await;
    release.notify_one();
    // The removal still reaches the database, so the withdrawal that is
    // active again needs a second write to survive a restart.
    until(|| finished.load(Ordering::Relaxed) == 2).await;
    stop(persist).await;
    drop(reporter);

    let restarted = load(&path, &db).await;
    let route = probe_legacy(&restarted.0.catalog).await;
    assert_sends(&restarted, &[180]).await;
    assert_eq!(
        route.0.lock().unwrap().len(),
        1,
        "withdrawal must suppress catalog.get"
    );
}

#[tokio::test]
async fn a_vanished_file_hides_prices_until_status_answers_again() {
    let (dir, store) = temp_store();
    let path = catalog_trust_path(dir.path());
    write(&path, &verified(OLD));
    let reporter = load(&path, &store).await;
    let cache = &reporter.0.catalog;
    refresh(cache, 1, &verified(OLD), 50_000_000).await;
    let mut budget = tracker(&reporter, (0..3).map(|_| Answer::Reply(ALLOW)));
    sends(&reporter, &mut budget, 150).await;
    std::fs::remove_file(&path).unwrap();
    expire_check(cache).await;
    // The status answer from before the file changed must not vouch for it.
    sends(&reporter, &mut budget, 180).await;
    status_only(cache, Some(status_with(1, &verified(OLD)))).await;
    sends(&reporter, &mut budget, 150).await;
}

#[tokio::test]
async fn recovered_restart_accepts_the_legacy_status_and_data_wire() {
    let (dir, db) = temp_store();
    let path = catalog_trust_path(dir.path());
    db.save(Some(Withdrawal {
        id: Some(STOP.into()),
        held_id: Some(OLD.into()),
        seen_at_ms: 100,
    }))
    .await
    .unwrap();
    let (reporter, persist) = start(&path, latch::McDb(db.0.clone())).await;
    let cache = &reporter.0.catalog;
    status_only(cache, Some(status_with(1, &verified(NEW)))).await;
    until(|| cache.state().withdrawal.is_none()).await;
    assert_sends(&reporter, &[180]).await;
    stop(persist).await;
    drop(reporter);

    // A verified new id ends the withdrawal. With no active withdrawal and
    // no readable file, a legacy producer can supply id-less prices again.
    let restarted = load(&path, &db).await;
    let route = probe_legacy(&restarted.0.catalog).await;
    route.assert_finished();
    assert_sends(&restarted, &[150]).await;
}

#[tokio::test]
async fn idless_refusal_after_recovery_creates_a_new_durable_withdrawal() {
    let (dir, db) = temp_store();
    let path = catalog_trust_path(dir.path());
    db.save(Some(Withdrawal {
        id: Some(STOP.into()),
        held_id: Some(OLD.into()),
        seen_at_ms: 100,
    }))
    .await
    .unwrap();
    let (reporter, persist) = start(&path, latch::McDb(db.0.clone())).await;
    let cache = &reporter.0.catalog;
    status_only(cache, Some(status_with(1, &verified(NEW)))).await;
    until(|| cache.state().withdrawal.is_none()).await;
    status_only(cache, Some(json!({"code": CODE_CATALOG_WITHDRAWN}))).await;
    assert_sends(&reporter, &[180]).await;
    until(|| cache.state().saved).await;
    let saved = db
        .load()
        .await
        .unwrap()
        .expect("new withdrawal must be saved");
    assert!(saved.id.is_none() && saved.held_id.is_none());
    stop(persist).await;
}
