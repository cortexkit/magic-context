// Wire and durable state of a plain move out and back, compared with the
// same scenario before marked comparison baselines were written.
use super::*;
use crate::agent_data::crash::{self, Mode, Plan};

fn table_digests(conn: &Connection) -> Vec<(String, String)> {
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    tables
        .into_iter()
        .filter_map(|t| {
            let query = if t == "schema_migrations_meta" {
                // The historical fixture predates chat_complete and the
                // outgoing owner. Keep every other part of the store.
                "SELECT key, CASE WHEN key GLOB 'agent_data_install:*' THEN json_remove(value,'$.chat_complete') ELSE value END
                 FROM schema_migrations_meta WHERE key NOT GLOB 'outgoing_hold:*'".into()
            } else {
                format!("SELECT * FROM \"{t}\"")
            };
            let mut st = conn.prepare(&query).ok()?;
            let w = st.column_count();
            let mut rows: Vec<String> = st
                .query_map([], |row| {
                    (0..w)
                        .map(|i| row.get::<_, rusqlite::types::Value>(i))
                        .collect::<Result<Vec<_>, _>>()
                })
                .ok()?
                .map(|r| format!("{:?}", r.unwrap()))
                .collect();
            rows.sort();
            if rows.is_empty() {
                return None;
            }
            Some((
                t.clone(),
                format!(
                    "{}:{}",
                    rows.len(),
                    &sha256(rows.join("\n").as_bytes())[..16]
                ),
            ))
        })
        .collect()
}

fn journal_with_raw_baseline(machine: &Machine, body: &str) -> String {
    let saved = machine.entry("s1").unwrap().baseline.unwrap();
    assert_eq!(saved, machine.marked_fingerprint("s1"));
    assert_ne!(saved, body);
    let bytes = String::from_utf8(machine.journal_bytes()).unwrap();
    let field = format!("\"baseline\": {}", serde_json::to_string(&saved).unwrap());
    assert_eq!(bytes.matches(&field).count(), 1);
    // Change just this string token; retain the exact rest of the file.
    let raw = format!("\"baseline\": {}", serde_json::to_string(body).unwrap());
    bytes.replacen(&field, &raw, 1)
}

/// Verify the saved undo digest, then derive the previous format's digest
/// by changing exactly the embedded session entry's baseline token.
fn undo_digests(machine: &Machine, prior: &str, prior_raw: &str) -> (String, String, String) {
    let journal = machine.module.journal().contents().unwrap();
    let one = &journal.cuts[BACK].imported[0];
    let image =
        std::fs::read_to_string(receiver::undo_file(&machine.db, BACK, &one.session_ref)).unwrap();
    let parsed: Value = serde_json::from_str(&image).unwrap();
    assert_eq!(parsed["journal"]["baseline"], prior);
    let digest = &journal.cuts[BACK].undo_images[&one.session_ref];
    assert_eq!(&sha256(image.as_bytes()), digest);
    let marked = format!("\"baseline\":{}", serde_json::to_string(prior).unwrap());
    let raw = format!("\"baseline\":{}", serde_json::to_string(prior_raw).unwrap());
    assert_eq!(image.matches(&marked).count(), 1);
    let previous_digest = sha256(image.replacen(&marked, &raw, 1).as_bytes());
    (one.session_ref.clone(), digest.clone(), previous_digest)
}

async fn plain_move_scenario() -> Vec<String> {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    publication(&a.conn(), "pub-s1-decided", "s1", PROJECT);
    fact(&a.conn(), "pub-s1-decided", 0, "applied", None);
    fact(&a.conn(), "pub-s1-decided", 1, "applied", None);
    publication(&a.conn(), "pub-s1-wait2", "s1", PROJECT);
    fact(&a.conn(), "pub-s1-wait2", 0, "retryable", None);
    let mut out = Vec::new();
    let prepared = a.send_out(CUT, &["s1"]).await;
    out.push(format!("out.prepare {prepared}"));
    out.push(format!(
        "out.diverged {:?}",
        b.diverged(CUT, &["s1"]).await.unwrap()
    ));
    out.push(format!(
        "out.import {}",
        b.op("import", CUT, &["s1"]).await.unwrap()
    ));
    a.release(CUT, &["s1"], "machine-b").await;
    out.push(format!(
        "out.activate {}",
        b.op("activate", CUT, &["s1"]).await.unwrap()
    ));
    out.push(format!(
        "a.closed.facts.s1 {:?}",
        facts(&a.conn(), "pub-s1")
    ));
    out.push(format!(
        "a.closed.facts.decided {:?}",
        facts(&a.conn(), "pub-s1-decided")
    ));
    let back = b.send_out(BACK, &["s1"]).await;
    out.push(format!("back.prepare {back}"));
    out.push(format!(
        "back.diverged {:?}",
        a.diverged(BACK, &["s1"]).await.unwrap()
    ));
    out.push(format!(
        "back.import {}",
        a.op("import", BACK, &["s1"]).await.unwrap()
    ));
    b.release(BACK, &["s1"], "machine-a").await;
    let prior = a.entry("s1").unwrap().baseline.unwrap();
    let prior_raw = a.module.journal().contents().unwrap().cuts[CUT].prepared[0]
        .body
        .clone();
    let plan = Plan::at("activate installing", 0, Mode::Pause);
    let (activated, (stream, actual_undo, previous_undo)) = tokio::join!(
        crash::PLAN.scope(Arc::clone(&plan), a.op("activate", BACK, &["s1"])),
        async {
            plan.reached().await;
            let digests = undo_digests(&a, &prior, &prior_raw);
            plan.go_on();
            digests
        }
    );
    out.push(format!("back.activate {}", activated.unwrap()));
    let a_body = a.module.journal().contents().unwrap().cuts[BACK].imported[0]
        .body
        .clone();
    let b_body = b.module.journal().contents().unwrap().cuts[BACK].prepared[0]
        .body
        .clone();
    let journal = journal_with_raw_baseline(&a, &a_body);
    let actual_token = format!("\"{stream}\": \"{actual_undo}\"");
    let previous_token = format!("\"{stream}\": \"{previous_undo}\"");
    assert_eq!(journal.matches(&actual_token).count(), 1);
    // The pinned whole-journal hash includes the old undo digest. Matching
    // it after the one-token change also proves the image's other bytes.
    out.push(format!(
        "a.journal {}",
        sha256(
            journal
                .replacen(&actual_token, &previous_token, 1)
                .as_bytes()
        )
    ));
    out.push(format!(
        "b.journal {}",
        sha256(journal_with_raw_baseline(&b, &b_body).as_bytes())
    ));
    out.push(format!("a.facts.s1 {:?}", facts(&a.conn(), "pub-s1")));
    out.push(format!(
        "a.facts.decided {:?}",
        facts(&a.conn(), "pub-s1-decided")
    ));
    out.push(format!(
        "a.facts.wait2 {:?}",
        facts(&a.conn(), "pub-s1-wait2")
    ));
    out.push(format!("a.commit_orders {:?}", commit_orders(&a.conn())));
    out.push(format!("a.gate {:?}", a.gate("s1")));
    for (machine, cut) in [(&a, BACK), (&b, CUT)] {
        let key = crate::agent_data::install::key(cut, HARNESS, "s1");
        let record = crate::move_batches::record(&machine.conn(), &key)
            .unwrap()
            .unwrap();
        assert_eq!(record["chat_complete"], true);
    }
    for (machine, expected) in [(&a, None), (&b, Some(BACK))] {
        let conn = machine.conn();
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM schema_migrations_meta WHERE key GLOB 'outgoing_hold:*'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, i64::from(expected.is_some()));
        assert_eq!(
            crate::agent_data::outgoing::owner(&conn, HARNESS, "s1")
                .unwrap()
                .as_deref(),
            expected
        );
    }
    for (t, d) in table_digests(&a.conn()) {
        out.push(format!("a.table {t} {d}"));
    }
    for (t, d) in table_digests(&b.conn()) {
        out.push(format!("b.table {t} {d}"));
    }
    out
}

/// Keep the reviewed byte witnesses for both directions, including both
/// journals with only the baseline strings and dependent undo digest restored.
#[tokio::test]
async fn r2_cross_plain_move_back_over_closed_copy() {
    let expected = include_str!("../../testdata/plain-move-before-neutral-baseline.txt");
    let volatile: Vec<_> = expected
        .lines()
        .filter_map(|line| line.strip_prefix("R2MOVE UNSTABLE "))
        .map(|line| line.rsplit_once(' ').unwrap().0)
        .collect();
    let mut got = plain_move_scenario().await;
    got.retain(|line| {
        !volatile
            .iter()
            .any(|key| line.rsplit_once(' ').is_some_and(|(name, _)| &name == key))
    });
    got.sort();
    let mut expected: Vec<_> = expected
        .lines()
        .filter_map(|line| line.strip_prefix("R2MOVE stable "))
        .collect();
    // Schema 122 adds the numbers line and its table. Schema 123 changes the
    // snapshot header and builds a local word index from the moved summaries.
    // Schema 124 changes the header again and adds local marks and indexes.
    // Schema 125 changes the header. Its compatibility mark stays at 124.
    // Schema 128 adds a local column to the summaries' table and sets an option of
    // the memories' and the primers' word index.
    // Keep every line of the original expected output these changes did not affect.
    // A table's line names the table before its rows' count and hash.
    let key = |line: &str| {
        if line.contains(".table ") {
            line.rsplit_once(' ').unwrap().0.to_owned()
        } else {
            line.split_once(' ').unwrap().0.to_owned()
        }
    };
    let changes = [
        include_str!("../../testdata/harness-change-move/cross-schema-122.txt"),
        include_str!("../../testdata/harness-change-move/cross-schema-123.txt"),
        include_str!("../../testdata/harness-change-move-124/cross-schema-124.txt"),
        // The late-vector sweep adds one install batch and advances the retirement plan epoch once more.
        include_str!("../../testdata/harness-change-move-124/cross-late-vectors.txt"),
        include_str!("../../testdata/harness-change-move-125/cross-schema-125.txt"),
        include_str!("../../testdata/harness-change-move-128/cross-schema-128.txt"),
    ];
    for line in changes.into_iter().flat_map(str::lines) {
        match expected.iter_mut().find(|old| key(old) == key(line)) {
            Some(previous) => *previous = line,
            None => expected.push(line),
        }
    }
    expected.sort_unstable();
    assert_eq!(got, expected);
}

/// An archived (closed) chat's project-keyed rows across a
/// fleet join, beside an open chat of the same project.
#[tokio::test]
async fn r2_cross_archived_chat_project_rows_after_join() {
    let old = "pj-0000000000000001";
    let new = "pj-0000000000000002";
    let (a, _) = machines(&["s1", "s2"]);
    seed(&a.conn(), "s1", old);
    seed(&a.conn(), "s2", old);
    a.conn()
        .execute("UPDATE memory_pending_facts SET project_path=?1", [old])
        .unwrap();
    for s in ["s1", "s2"] {
        a.conn().execute_batch(&format!(
                "INSERT INTO primer_candidates(project_path, harness, session_id, question, normalized_question, source_message_time, created_at)
                   VALUES ('{old}','{HARNESS}','{s}','why {s}?','why {s}',1,1);
                 INSERT INTO memory_decision_receipts(decision_key, project_path, fact_id, receipt_json, resolved_at)
                   VALUES ('k-{s}','{old}',(SELECT id FROM memory_pending_facts WHERE publication_id='pub-{s}' AND fact_index=1),'{{}}',1);
                 INSERT INTO notes(type, status, content, session_id, project_path, created_at, updated_at, harness)
                   VALUES ('smart', 'active', 'project note written in {s}', '{s}', '{old}', 1, 1, '{HARNESS}');"
            )).unwrap();
    }
    a.archive(ARCHIVED, &["s1"]).await;
    crate::legacy_projects::joins::apply_project_join_for_test(
        a.module.inner.db.as_ref().unwrap(),
        old,
        new,
    );
    for table in [
        "primer_candidates",
        "memory_decision_receipts",
        "notes",
        "session_projects",
        "memory_publications",
        "memory_pending_facts",
        "memory_stage_attempts",
    ] {
        let sid = if table == "memory_decision_receipts" {
            "decision_key"
        } else if table.starts_with("memory_p") && table != "memory_publications" {
            "publication_id"
        } else if table == "memory_publications" {
            "source_session_id"
        } else {
            "session_id"
        };
        let rows: Vec<(String, String)> = a
            .conn()
            .prepare(&format!(
                "SELECT {sid}, project_path FROM {table} ORDER BY 1, 2"
            ))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        eprintln!("R2JOINARCH {table} {rows:?}");
    }
}

/// A plain move back whose closed copy keeps a decided publication
/// with a dangling fact-block link (foreign keys are off in this store).
#[tokio::test]
async fn r2_cross_plain_move_back_with_a_dangling_link_in_a_kept_publication() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    publication(&a.conn(), "pub-s1-decided", "s1", PROJECT);
    fact(&a.conn(), "pub-s1-decided", 0, "applied", None);
    a.conn()
            .execute_batch(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO memory_fact_block_links(fact_id, block_id)
                 SELECT id, 999999 FROM memory_pending_facts WHERE publication_id='pub-s1-decided';",
            )
            .unwrap();
    move_session(&a, &b, CUT, "machine-b").await;
    b.send_out(BACK, &["s1"]).await;
    assert_eq!(a.diverged(BACK, &["s1"]).await.unwrap(), ["at_cut"]);
    a.op("import", BACK, &["s1"]).await.unwrap();
    b.release(BACK, &["s1"], "machine-a").await;
    a.op("activate", BACK, &["s1"]).await.unwrap();
    assert_eq!(a.gate("s1"), Ok(()));
    assert_eq!(
        count(
            &a.conn(),
            "SELECT count(*) FROM memory_fact_block_links WHERE block_id=999999"
        ),
        1
    );
}
