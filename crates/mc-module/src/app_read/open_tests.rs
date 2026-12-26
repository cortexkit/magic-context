use super::*;
use crate::app_read::fixture_tests::{head, Fixture, PROJECT};

fn closed(fixture: &Fixture) -> Replica {
    let mut replica = crate::app_read::tests::replica(None);
    replica.snapshots.clear();
    replica.stores.store = Some(fixture.dir.path().join("sessions.db"));
    replica.stores.context = Some(fixture.dir.path().join("context.db"));
    replica
}

/// Both stores are away when the module starts. The read after they came
/// back opens them, and the log names each once, however often it failed.
#[test]
fn a_store_closed_at_the_start_is_opened_by_a_later_read() {
    let fixture = Fixture::new();
    fixture.add_summary();
    let mut replica = closed(&fixture);
    let paths = [
        replica.stores.store.clone().unwrap(),
        replica.stores.context.clone().unwrap(),
    ];
    let away = |path: &PathBuf| path.with_extension("away");
    for path in &paths {
        std::fs::rename(path, away(path)).unwrap();
    }
    let start = Instant::now();
    let mut log = crate::test_log::capture();
    for minute in 0..3 {
        replica.open_stores(start + TRY_AGAIN * minute);
        assert!(replica.load_failed);
    }
    assert_eq!(log.count("opening a store failed"), 2, "{}", log.text());
    log.stop();
    let compartment = json!({"session":head(),"compartment_id":"1"});
    let refused = replica.read("context.compartment", &compartment);
    assert_eq!(refused.unwrap_err().code, "store_unavailable");

    for path in &paths {
        std::fs::rename(away(path), path).unwrap();
    }
    // At most one try a minute.
    replica.open_stores(start + TRY_AGAIN * 2 + Duration::from_secs(59));
    assert!(replica.store.is_none() && replica.context.is_none());
    replica.open_stores(start + TRY_AGAIN * 3);
    assert!(!replica.load_failed);
    replica.read("context.compartment", &compartment).unwrap();
    let page = replica
        .read("sessions.page", &json!({"project":PROJECT}))
        .unwrap();
    assert_eq!(page["sessions"].as_array().unwrap().len(), 3);
    // Open stores are left alone.
    let tried = replica.stores.tried;
    replica.open_stores(start + TRY_AGAIN * 9);
    assert_eq!(replica.stores.tried, tried);
}

/// The reader's thread tries on its own when a read comes.
#[tokio::test]
async fn reads_try_a_closed_store_again() {
    let fixture = Fixture::new();
    let path = fixture.dir.path().join("sessions.db");
    let away = path.with_extension("away");
    std::fs::rename(&path, &away).unwrap();
    let app = AppRead::new(Some(path.clone()), None);
    let page = json!({"project":PROJECT});
    let refused = app.read("sessions.page", page.clone()).await;
    assert_eq!(refused.unwrap_err().code, "project_unknown");
    std::fs::rename(&away, &path).unwrap();
    app.forget_store_try().await;
    // The project is known now; only its notes are in the other store.
    let refused = app.read("sessions.page", page).await;
    assert_eq!(refused.unwrap_err().code, "store_unavailable");
}

/// A Setup seen while the store was closed names a session's project; the
/// late read of the store doesn't file the session under an older one.
#[test]
fn a_late_load_keeps_what_setups_said() {
    let fixture = Fixture::new();
    let mut replica = closed(&fixture);
    replica.session_seen(head(), "pj-now".into(), "/work".into(), "head".into());
    replica.open_stores(Instant::now());
    assert!(replica.apps.projects["pj-now"].sessions.contains(&head()));
    assert!(!replica.apps.projects[PROJECT].sessions.contains(&head()));
    assert_eq!(replica.apps.projects[PROJECT].sessions.len(), 2);
}
