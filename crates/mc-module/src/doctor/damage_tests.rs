use std::io::{Read, Seek, SeekFrom, Write};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::trace::{TraceEvent, TraceEventCodes};

use super::*;

const DAMAGED: &str = "store.damaged";
const PRIVATE_ROW: &str = "PRIVATE_ROW_IN_DAMAGED_TABLE";

fn full(fixture: &Fixture) -> Vec<Finding> {
    check_at(
        fixture.home.path(),
        &Budget::new(Mode::Full, Instant::now),
        NOW,
    )
}

fn has(findings: &[Finding], id: &str) -> bool {
    findings.iter().any(|finding| finding.id().as_str() == id)
}

fn add_payload(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("CREATE TABLE damage_payload(body TEXT)")
        .unwrap();
    conn.execute("INSERT INTO damage_payload VALUES (?1)", [PRIVATE_ROW])
        .unwrap();
}

fn destroy_root(path: &Path, object: &str) {
    let conn = stores::immutable(path).unwrap();
    let root: u64 = conn
        .query_row(
            "SELECT rootpage FROM main.sqlite_schema WHERE name = ?1",
            [object],
            |row| crate::store::read_unsigned(row, 0),
        )
        .unwrap();
    let size: u64 = conn
        .query_row("PRAGMA page_size", [], |row| {
            crate::store::read_unsigned(row, 0)
        })
        .unwrap();
    assert!(root > 1, "fixture must not overwrite the database header");
    drop(conn);

    let at = SeekFrom::Start((root - 1) * size);
    let mut file = File::options().read(true).write(true).open(path).unwrap();
    let mut page = vec![0; size as usize];
    file.seek(at).unwrap();
    file.read_exact(&mut page).unwrap();
    assert_ne!(page[0], 0);
    // Break the page type without erasing any of the row payload.
    page[0] = 0;
    file.seek(at).unwrap();
    file.write_all(&page).unwrap();
}

#[test]
fn full_check_finds_a_destroyed_table_page_but_quick_does_not() {
    let f = Fixture::healthy();
    let path = f.data.join(CONTEXT_DB);
    add_payload(&path);
    destroy_root(&path, "damage_payload");
    let quick = f.findings();
    assert!(!has(&quick, DAMAGED));
    assert!(!has(&quick, "store.unreadable"));
    assert_eq!(
        expect(&full(&f), DAMAGED, Severity::Error)["context_damaged_count"],
        1
    );
}

#[test]
fn damaged_finding_names_the_table_without_sqlite_messages_or_row_text() {
    let f = Fixture::healthy();
    let path = f.data.join(SESSION_DB);
    add_payload(&path);
    destroy_root(&path, "damage_payload");
    assert!(fs::read(&path)
        .unwrap()
        .windows(PRIVATE_ROW.len())
        .any(|bytes| bytes == PRIVATE_ROW.as_bytes()));
    let findings = full(&f);
    let item = findings
        .iter()
        .find(|f| f.id().as_str() == DAMAGED)
        .unwrap();
    assert_eq!(item.fix().class(), FixClass::None);
    assert_eq!(
        expect(&findings, DAMAGED, Severity::Error),
        serde_json::json!({
            "sessions_damaged_count": 1,
            "sessions_path": {"category": "data", "path": fs::canonicalize(&path).unwrap()},
            "sessions_table_1_code": "damage_payload",
        })
    );
    assert!(!serde_json::to_string(&findings)
        .unwrap()
        .contains(PRIVATE_ROW));
    CheckOutput::new(findings).unwrap();
}

#[test]
fn full_check_finds_a_destroyed_index_page_under_its_table() {
    let f = Fixture::healthy();
    let path = f.data.join(CONTEXT_DB);
    add_payload(&path);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE INDEX payload_index ON damage_payload(body)")
        .unwrap();
    drop(conn);
    destroy_root(&path, "payload_index");
    let damage = expect(&full(&f), DAMAGED, Severity::Error);
    assert_eq!(damage["context_damaged_count"], 1);
    assert_eq!(damage["context_table_1_code"], "damage_payload");
}

#[test]
fn damaged_tables_in_both_stores_share_one_finding() {
    let f = Fixture::healthy();
    for db in [SESSION_DB, CONTEXT_DB] {
        let path = f.data.join(db);
        add_payload(&path);
        destroy_root(&path, "damage_payload");
    }
    let findings = full(&f);
    assert_eq!(
        findings
            .iter()
            .filter(|f| f.id().as_str() == DAMAGED)
            .count(),
        1
    );
    let damage = expect(&findings, DAMAGED, Severity::Error);
    assert_eq!(damage["context_damaged_count"], 1);
    assert_eq!(damage["sessions_damaged_count"], 1);
    assert_eq!(damage["context_table_1_code"], "damage_payload");
    assert_eq!(damage["sessions_table_1_code"], "damage_payload");
}

#[test]
fn full_check_counts_all_damaged_tables_but_names_at_most_ten() {
    let f = Fixture::healthy();
    let path = f.data.join(CONTEXT_DB);
    let conn = Connection::open(&path).unwrap();
    let names = std::iter::once(String::new())
        .chain((0..10).map(|i| format!("damage'{i:02}")))
        .collect::<Vec<_>>();
    for name in &names {
        conn.execute_batch(&format!("CREATE TABLE \"{name}\"(body TEXT)"))
            .unwrap();
    }
    drop(conn);
    for name in &names {
        destroy_root(&path, name);
    }
    let damage = expect(&full(&f), DAMAGED, Severity::Error);
    assert_eq!(damage["context_damaged_count"], 11);
    assert_eq!(damage["context_table_1_code"], "-");
    assert_eq!(damage["context_table_2_code"], "damage-00");
    assert_eq!(damage["context_table_10_code"], "damage-08");
    assert!(damage.get("context_table_11_code").is_none());
}

#[test]
fn full_check_reports_no_damage_or_incomplete_scan_for_sound_stores() {
    let findings = full(&Fixture::healthy());
    assert!(!has(&findings, DAMAGED));
    assert!(!has(&findings, INCOMPLETE_ID));
}

#[test]
fn full_check_does_not_open_a_store_in_use() {
    let f = Fixture::healthy();
    let path = f.data.join(CONTEXT_DB);
    add_payload(&path);
    destroy_root(&path, "damage_payload");
    fs::write(f.data.join(files::sidecar(CONTEXT_DB, "wal")), []).unwrap();
    let before = fs::read(&path).unwrap();
    let mut findings = Vec::new();
    let scan = stores::check_with_open(
        &f.data(),
        NOW,
        &Budget::new(Mode::Full, Instant::now),
        &mut findings,
        |_| panic!("a store with a WAL must not be opened"),
    );
    assert!(scan.evidence().is_empty());
    assert!(!has(&findings, DAMAGED));
    expect(&findings, "store.in_use", Severity::Info);
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn full_check_reports_a_non_sqlite_file_as_unreadable_only() {
    let f = Fixture::new();
    let path = f.data.join(CONTEXT_DB);
    fs::write(&path, [b'x'; 200]).unwrap();
    chmod(&path, 0o600);
    let findings = full(&f);
    assert_eq!(findings.len(), 1, "{findings:?}");
    expect(&findings, "store.unreadable", Severity::Error);
}

#[test]
fn expired_full_budget_interrupts_a_table_and_keeps_earlier_damage() {
    let f = Fixture::new();
    let sessions = f.data.join(SESSION_DB);
    drop(Store::open(&sessions).unwrap());
    add_payload(&sessions);
    destroy_root(&sessions, "damage_payload");
    let context = Connection::open(f.data.join(CONTEXT_DB)).unwrap();
    context
        .execute_batch(
            "CREATE TABLE schema_migrations(version INTEGER);
         CREATE TABLE a_long(body TEXT);
         CREATE TABLE z_last(body TEXT);
         WITH RECURSIVE rows(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM rows WHERE i < 5000)
         INSERT INTO a_long SELECT 'test' FROM rows;",
        )
        .unwrap();
    drop(context);

    let start = Instant::now();
    let minutes = Arc::new(AtomicU32::new(0));
    let clock = Arc::clone(&minutes);
    let budget = Budget::new(Mode::Full, move || {
        start + Duration::from_secs(u64::from(clock.load(Ordering::Relaxed)) * 60)
    });
    let mut findings = Vec::new();
    let scan = stores::check_with_open(&f.data(), NOW, &budget, &mut findings, |path| {
        minutes.store(10, Ordering::Relaxed);
        let mut conn = stores::immutable(path)?;
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |event: TraceEvent<'_>| {
                if matches!(event, TraceEvent::Stmt(_, sql) if sql.contains("quick_check('a_long')")) {
                    minutes.store(20, Ordering::Relaxed);
                }
            }),
        )?;
        Ok(conn)
    });
    findings.push(incomplete_finding(scan.evidence(), &budget));
    let damage = expect(&findings, DAMAGED, Severity::Error);
    assert_eq!(damage["sessions_table_1_code"], "damage_payload");
    assert!(damage.get("context_damaged_count").is_none());
    let incomplete = expect(&findings, INCOMPLETE_ID, Severity::Info);
    assert_eq!(incomplete["damage_budget_ms"], 1_200_000.0);
    // a_long started (and was interrupted), schema_migrations and z_last did not.
    assert_eq!(incomplete["damage_tables_not_checked"], 3);
}

#[test]
fn full_check_classifies_damage_in_a_table_the_normal_read_needs() {
    let f = Fixture::healthy();
    destroy_root(&f.data.join(CONTEXT_DB), "schema_migrations");
    expect(&f.findings(), "store.unreadable", Severity::Error);
    let findings = full(&f);
    assert!(!has(&findings, "store.unreadable"));
    assert_eq!(
        expect(&findings, DAMAGED, Severity::Error)["context_table_1_code"],
        "schema_migrations"
    );
}

#[test]
fn full_check_reports_an_ordinary_sql_error_as_not_checked_not_damaged() {
    let f = Fixture::healthy();
    add_payload(&f.data.join(CONTEXT_DB));
    let budget = Budget::new(Mode::Full, Instant::now);
    let mut findings = Vec::new();
    let scan = stores::check_with_open(&f.data(), NOW, &budget, &mut findings, |path| {
        let mut conn = stores::immutable(path)?;
        conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Pragma {
                pragma_name: "quick_check",
                pragma_value: Some("damage_payload"),
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))?;
        Ok(conn)
    });
    findings.push(incomplete_finding(scan.evidence(), &budget));
    assert!(!has(&findings, DAMAGED));
    assert!(!has(&findings, "store.unreadable"));
    let incomplete = expect(&findings, INCOMPLETE_ID, Severity::Info);
    assert_eq!(incomplete["damage_tables_not_checked"], 1);
    assert!(incomplete.get("damage_budget_ms").is_none());
}
