use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::invoke;
use crate::context_db::ContextDb;
use crate::count::Counter;
use crate::store::Store;
use crate::summary::stretch::print::{render_fold, FoldedHistory, Run};
use crate::summary::stretch::write::child::{Text, WriteOutcome};
use crate::summary::stretch::{cut_history_stretches, write, HistoryStretch};
use crate::summary::validate::ValidatedCompartment;

const MODEL: &str = "xai/grok-code-fast-1";
const HARNESS: &str = "opencode";
const SESSION: &str = "lab-fixture";

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    store: PathBuf,
    live: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let live = root.join("live");
        let store = root.join("store");
        fs::create_dir(&live).unwrap();
        fs::create_dir(&store).unwrap();
        fs::write(live.join("context.db"), "stand-in live bytes").unwrap();
        Self {
            _tmp: tmp,
            root,
            store,
            live,
        }
    }

    fn invoke(&self, store: &Path, out: &Path, extra: &[&str]) -> (bool, String, String) {
        let mut args: Vec<OsString> = [
            "--store",
            store.to_str().unwrap(),
            "--session",
            SESSION,
            "--harness",
            HARNESS,
            "--model",
            MODEL,
            "--budget",
            "73",
            "--budget",
            "6000",
            "--out",
            out.to_str().unwrap(),
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        args.extend(extra.iter().map(OsString::from));
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let exit = invoke(
            args,
            || Ok(vec![self.live.clone()]),
            &mut stdout,
            &mut stderr,
        );
        (
            exit == std::process::ExitCode::SUCCESS,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    fn run(&self, name: &str, extra: &[&str]) -> PathBuf {
        let out = self.root.join(name);
        let (ok, stdout, stderr) = self.invoke(&self.store, &out, extra);
        assert!(ok, "{stderr}");
        assert!(stdout.contains(&*out.to_string_lossy()), "{stdout}");
        assert_eq!(read_json(&out, "run.json")["status"], "complete");
        out
    }
}

fn read_json(dir: &Path, name: &str) -> Value {
    serde_json::from_slice(&fs::read(dir.join(name)).unwrap()).unwrap()
}

fn summary(sequence: u64) -> ValidatedCompartment {
    ValidatedCompartment {
        sequence,
        start_message: 10 * sequence,
        end_message: 10 * sequence + 9,
        title: format!("Summary {sequence}"),
        content: "Detailed transcript. ".repeat(30),
        p1: Some("Detailed transcript. ".repeat(30)),
        p2: Some("oversized writer input for the separate cut ".repeat(8_000)),
        p3: Some("Condensed transcript. ".repeat(12)),
        p4: Some("A summary in a sentence.".into()),
        importance: Some(50),
        start_message_id: format!("start-{sequence}"),
        end_message_id: format!("end-{sequence}"),
        episode_type: None,
    }
}

fn fixture_db(fixture: &Fixture) -> ContextDb {
    let db = ContextDb::create(&fixture.store.join("context.db")).unwrap();
    let mut rows = (1..=5).map(summary).collect::<Vec<_>>();
    let mut empty = summary(6);
    empty.title.clear();
    empty.content.clear();
    (empty.p1, empty.p2, empty.p3, empty.p4) = (None, None, None, None);
    rows.push(empty);
    db.append_compartments(HARNESS, SESSION, &rows, 1).unwrap();
    db
}

fn pressured_fixture_db(fixture: &Fixture) -> ContextDb {
    let db = fixture_db(fixture);
    // Keep the old summaries below the visibility threshold at a budget
    // whose stretch share can still admit their one-line text.
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE compartments SET content = ?1, p1 = ?1, p3 = ?2, p4 = ?2 WHERE sequence <= 5",
            rusqlite::params![
                "Detailed transcript. ".repeat(150),
                "Condensed transcript. ".repeat(80)
            ],
        )
        .unwrap();
        conn.execute_batch(
            "DELETE FROM compartments WHERE sequence = 6;
            UPDATE compartments SET p2 = 'The current work' WHERE sequence = 5;",
        )
        .unwrap();
    });
    let tail: Vec<_> = (6..=90)
        .map(|sequence| {
            let body =
                format!("Recent work {sequence} includes a decision and a verification step.");
            ValidatedCompartment {
                sequence,
                start_message: 10 * sequence,
                end_message: 10 * sequence + 9,
                title: format!("Recent work {sequence}"),
                content: body.clone(),
                p1: Some(body.clone()),
                p2: Some(body.clone()),
                p3: Some(body.clone()),
                p4: Some(body),
                importance: Some(95),
                start_message_id: format!("start-{sequence}"),
                end_message_id: format!("end-{sequence}"),
                episode_type: None,
            }
        })
        .collect();
    db.append_compartments(HARNESS, SESSION, &tail, 1).unwrap();
    db
}

fn reply(first: &str, last: &str) -> String {
    format!("=== P1 ===\n{first}\n=== P2 ===\nLighter narrative\n=== P3 ===\nCondensed narrative\n=== P4 ===\n{last}")
}

fn entry(cut: &Value, raw_reply: &str) -> Value {
    json!({"stretch_index": cut["stretch_index"], "input_fingerprint": cut["input_fingerprint"], "reply": raw_reply})
}

fn text(first: Option<&str>, last: &str) -> [Option<String>; 4] {
    [
        first,
        Some("Lighter narrative"),
        Some("Condensed narrative"),
        Some(last),
    ]
    .map(|form| form.map(str::to_owned))
}

fn expected_counts(fold: &FoldedHistory, eligible: usize) -> String {
    (1..=5)
        .map(|form| {
            fold.summary_items
                .iter()
                .filter(|&&(_, tier, _)| tier == form)
                .count()
        })
        .chain([eligible - fold.summary_items.len()])
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("/")
}

#[test]
fn offline_cut_export_import_and_calibrated_folds() {
    let fixture = Fixture::new();
    drop(pressured_fixture_db(&fixture));
    let saved = fs::read(fixture.store.join("context.db")).unwrap();
    let export = fixture.run("export", &["--export-inputs", "--budget", "600"]);
    let cuts = read_json(&export, "stretches.json");
    let cuts = cuts.as_array().unwrap();
    assert_eq!(cuts.len(), 4, "the fifth summary is still open");
    for (i, cut) in cuts.iter().enumerate() {
        let index = i + 1;
        assert_eq!(cut["stretch_index"], index);
        let bytes = fs::read(export.join(format!("inputs/stretch-{index:03}.md"))).unwrap();
        assert_eq!(
            cut["input_fingerprint"],
            format!("{:x}", Sha256::digest(&bytes))
        );
        assert!(String::from_utf8(bytes).unwrap().starts_with(&format!(
            "## {}-{} · importance 50 · Summary {index}\n",
            index * 10,
            index * 10 + 9
        )));
    }

    let mut wrong = entry(&cuts[0], &reply("Narrative", "Short old history"));
    wrong["input_fingerprint"] = json!("wrong");
    let texts = fixture.root.join("input.json");
    let mut entries = vec![
        wrong,
        entry(&cuts[0], "=== P1 ===\nMissing forms"),
        entry(&cuts[0], &reply("Messages 10-20", "Short history")),
    ];
    entries.extend(
        cuts.iter()
            .map(|cut| entry(cut, &reply(&"é".repeat(3_001), "Short old history"))),
    );
    entries.push(entry(
        &cuts[0],
        &reply("Duplicate entry", "Must not replace"),
    ));
    fs::write(&texts, serde_json::to_vec(&entries).unwrap()).unwrap();
    let out = fixture.run(
        "import",
        &["--texts", texts.to_str().unwrap(), "--budget", "600"],
    );
    let reports = read_json(&out, "texts.json");
    for (i, reason) in ["fingerprint", "markers", "outside"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(reports[i]["status"], "refused");
        assert!(
            reports[i]["reason"].as_str().unwrap().contains(reason),
            "{reports}"
        );
    }
    for i in 3..7 {
        assert_eq!(reports[i]["status"], "stored");
        assert_eq!(reports[i]["form_lengths"], json!([null, 17, 19, 17]));
    }
    assert_eq!(reports[7]["status"], "refused");
    assert!(reports[7]["reason"].as_str().unwrap().contains("duplicate"));
    // Only file timestamps witness the manifest being published last because
    // the export exposes no portable artifact finalization event.
    let finished = fs::metadata(out.join("run.json"))
        .unwrap()
        .modified()
        .unwrap();
    for artifact in fs::read_dir(&out).unwrap() {
        assert!(artifact.unwrap().metadata().unwrap().modified().unwrap() <= finished);
    }

    let counter = Counter::for_model(Some(MODEL));
    assert_eq!(counter.calibration().prose_ratio, 0.880137);
    let table = fs::read_to_string(out.join("table.md")).unwrap();
    assert!(table.contains(MODEL));
    let db = ContextDb::open(&fixture.store.join("context.db")).unwrap();
    assert!(db.history_stretches(HARNESS, SESSION).unwrap().is_empty());
    let rows = db.compartments(HARNESS, SESSION).unwrap();
    let stretches: Vec<_> = (1..=4)
        .map(|i| HistoryStretch {
            stretch_index: i,
            first_sequence: i,
            last_sequence: i,
            first_message: 10 * i,
            last_message: 10 * i + 9,
            members: 1,
            forms: text(None, "Short old history"),
            ..Default::default()
        })
        .collect();
    for (budget, local) in [(73, 82), (600, 681), (6000, 6817)] {
        let plain = fs::read_to_string(out.join(format!("budget-{budget}-without.txt"))).unwrap();
        let with = fs::read_to_string(out.join(format!("budget-{budget}-with.txt"))).unwrap();
        let rendered = render_fold(
            &rows,
            counter,
            &Default::default(),
            Run::without_stretches(local as f64),
        );
        assert_eq!(plain, rendered.block);
        assert_eq!(
            plain,
            fs::read_to_string(export.join(format!("budget-{budget}-without.txt"))).unwrap()
        );
        let line = table
            .lines()
            .find(|line| line.starts_with(&format!("| {budget} | {local} |")))
            .unwrap_or_else(|| panic!("{table}"));
        let run = Run::new(
            &stretches,
            &rows,
            local as f64,
            counter,
            &Default::default(),
            false,
        );
        let with_expected = render_fold(&rows, counter, &Default::default(), run);
        assert_eq!(with, with_expected.block);
        let cells: Vec<_> = line.split('|').map(str::trim).collect();
        let printed: Vec<_> = with_expected
            .printed_stretches
            .iter()
            .map(|item| format!("{}:P{}", item.stretch_index, item.level))
            .collect();
        assert_eq!(
            cells[4],
            if printed.is_empty() {
                "—".into()
            } else {
                printed.join(", ")
            }
        );
        assert_eq!(cells[5], with_expected.printed_tokens.to_string());
        assert_eq!(cells[6], expected_counts(&rendered, 90));
        assert_eq!(
            cells[7],
            expected_counts(&with_expected, 90 - printed.len())
        );
        assert_eq!(
            cells[8],
            if with_expected.no_rest_budget {
                "yes"
            } else {
                "no"
            }
        );
        if budget == 600 {
            assert_ne!(plain, with, "{line}");
            assert!(with.contains("Lighter narrative"), "{with}");
            assert!(cells[4].starts_with("1:P2"), "{line}");
        } else if budget == 73 {
            assert_eq!(plain, with);
            assert!(!with.contains("Short old history"), "{with}");
            assert_eq!(&cells[3..=5], ["—", "—", "0"]);
        } else {
            assert_eq!(plain, with);
            assert!(line.contains("90/0/0/0/0/0"), "{line}");
        }
    }
    drop(db);
    assert_eq!(fs::read(fixture.store.join("context.db")).unwrap(), saved);
}

#[test]
fn texts_file_replaces_copied_texts_only_when_given() {
    let fixture = Fixture::new();
    let db = pressured_fixture_db(&fixture);
    cut_history_stretches(&db, HARNESS, SESSION, 1).unwrap();
    for stretch in db.history_stretches(HARNESS, SESSION).unwrap() {
        assert!(write::store::commit(
            &db,
            HARNESS,
            SESSION,
            &stretch,
            &WriteOutcome::Written(Text {
                forms: [1, 2, 3, 4].map(|form| Some(format!("Copied original text P{form}"))),
                form_tokens: [Some(3); 4],
                model: "original/model".into(),
            }),
            1
        )
        .unwrap());
    }
    drop(db);
    let saved = fs::read(fixture.store.join("context.db")).unwrap();
    let output = fixture.run("as-copied", &["--budget", "600"]);
    let with = |dir: &Path| fs::read_to_string(dir.join("budget-600-with.txt")).unwrap();
    assert!(with(&output).contains("Copied original text"));
    assert_eq!(read_json(&output, "texts.json"), json!([]));
    let cuts = read_json(&output, "stretches.json");
    assert_eq!(cuts[3]["form_tokens"], json!([3, 3, 3, 3]));

    let texts = fixture.root.join("only-new.json");
    fs::write(
        &texts,
        serde_json::to_vec(&vec![entry(
            &cuts[0],
            &reply("One new narrative", "Replacement text"),
        )])
        .unwrap(),
    )
    .unwrap();
    let output = fixture.root.join("with-file");
    let (ok, stdout, stderr) = fixture.invoke(
        &fixture.store,
        &output,
        &["--texts", texts.to_str().unwrap(), "--budget", "600"],
    );
    assert!(ok, "{stderr}");
    assert!(stdout.contains("Copied texts cleared: 4"), "{stdout}");
    assert_eq!(read_json(&output, "texts.json")[0]["status"], "stored");
    let replaced = read_json(&output, "stretches.json");
    assert_eq!(
        replaced[0]["input_fingerprint"],
        cuts[0]["input_fingerprint"]
    );
    assert_eq!(replaced[3]["form_tokens"], json!([null, null, null, null]));
    assert_eq!(
        with(&output),
        fs::read_to_string(output.join("budget-600-without.txt")).unwrap(),
        "first fill cannot use missing copied texts"
    );
    let complete = cuts.as_array().unwrap().iter().map(|cut| {
        entry(cut, "=== P1 ===\nReplacement text\n=== P2 ===\nReplacement text\n=== P3 ===\nReplacement text\n=== P4 ===\nReplacement text")
    }).collect::<Vec<_>>();
    fs::write(&texts, serde_json::to_vec(&complete).unwrap()).unwrap();
    let output = fixture.run(
        "complete-replacement",
        &["--texts", texts.to_str().unwrap(), "--budget", "600"],
    );
    let replaced = with(&output);
    assert!(replaced.contains("Replacement text"), "{replaced}");
    assert!(!replaced.contains("Copied original text"), "{replaced}");
    assert_eq!(fs::read(fixture.store.join("context.db")).unwrap(), saved);
}

#[test]
fn replays_wal_dates_and_uses_saved_dates_only_for_the_requested_runner() {
    let fixture = Fixture::new();
    let db = fixture_db(&fixture);
    let path = fixture.store.join("context.db");
    db.with_connection(|conn| {
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    });
    let before = fs::read(&path).unwrap();
    db.with_connection(|conn| {
        // Only the WAL knows this inner message's time. Boundary dates need
        // the nearest-time lookup, not just the exact one.
        conn.execute(
            "INSERT INTO message_fts_rowid_map VALUES (?1,11,1,1704067200000)",
            [SESSION],
        )
        .unwrap();
    });
    assert_eq!(fs::read(&path).unwrap(), before);
    let wal = fs::read(path.with_file_name("context.db-wal")).unwrap();
    let sessions = fixture.store.join("sessions.db");
    drop(Store::open(&sessions).unwrap());
    let conn = rusqlite::Connection::open(&sessions).unwrap();
    conn.execute(
        "INSERT INTO app_read_message_index VALUES ('runner',?1,?2,'start-1',10,1706745600000),
        ('runner',?1,?2,'end-1',19,1706832000000)",
        [HARNESS, SESSION],
    )
    .unwrap();
    drop(conn);

    for (name, extra, day) in [
        ("search", &[][..], "2024-01-01"),
        ("wrong-runner", &["--runner", "other"][..], "2024-01-01"),
        ("saved", &["--runner", "runner"][..], "2024-02-01→02"),
    ] {
        let out = fixture.run(name, extra);
        let block = fs::read_to_string(out.join("budget-6000-without.txt")).unwrap();
        assert!(block.contains(&format!("## 10-19 · {day}")), "{block}");
    }
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(
        fs::read(path.with_file_name("context.db-wal")).unwrap(),
        wal
    );
    drop(db);
}

#[test]
fn refuses_protected_links_and_existing_output_before_creating_any_output() {
    let fixture = Fixture::new();
    let out = fixture.root.join("report");
    let refuse = |store: &Path, out: &Path, expected: &str| {
        let (ok, stdout, stderr) = fixture.invoke(store, out, &[]);
        assert!(!ok);
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains(expected), "{stderr}");
    };
    refuse(&fixture.live, &out, "protected");
    let linked_dir = fixture.root.join("linked-dir");
    symlink(&fixture.store, &linked_dir).unwrap();
    refuse(&linked_dir, &out, "symbolic link");
    let db_file = fixture.store.join("context.db");
    let live_db = fixture.live.join("context.db");
    symlink(&live_db, &db_file).unwrap();
    refuse(&fixture.store, &out, "symbolic link");
    fs::remove_file(&db_file).unwrap();
    fs::hard_link(&live_db, &db_file).unwrap();
    refuse(&fixture.store, &out, "hard link");
    fs::remove_file(&db_file).unwrap();
    drop(fixture_db(&fixture));
    let sidecar = fixture.store.join("context.db-wal");
    fs::hard_link(&live_db, &sidecar).unwrap();
    refuse(&fixture.store, &out, "hard link");
    fs::remove_file(&sidecar).unwrap();
    refuse(&fixture.store, &fixture.live.join("out"), "protected");
    refuse(&fixture.store, &linked_dir.join("out"), "symbolic link");
    let (_, _, error) = fixture.invoke(
        &fixture.store,
        &out,
        &["--texts", live_db.to_str().unwrap()],
    );
    assert!(error.contains("protected"), "{error}");
    let texts_link = fixture.root.join("linked-texts.json");
    symlink(&live_db, &texts_link).unwrap();
    let (_, _, error) = fixture.invoke(
        &fixture.store,
        &out,
        &["--texts", texts_link.to_str().unwrap()],
    );
    assert!(error.contains("symbolic link"), "{error}");
    assert!(!out.exists());
    fs::create_dir(&out).unwrap();
    fs::write(out.join("keep"), "sentinel").unwrap();
    refuse(&fixture.store, &out, "already exists");
    assert_eq!(fs::read_to_string(out.join("keep")).unwrap(), "sentinel");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&fixture.live).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(live_db).unwrap(), "stand-in live bytes");
}

#[test]
fn corrupt_store_fails_after_output_creation_with_error_manifest() {
    let fixture = Fixture::new();
    fs::write(fixture.store.join("context.db"), "not a database").unwrap();
    let out = fixture.root.join("failed");
    let (ok, stdout, stderr) = fixture.invoke(&fixture.store, &out, &[]);
    assert!(!ok);
    assert!(stdout.contains(&*out.to_string_lossy()), "{stdout}");
    let manifest = read_json(&out, "run.json");
    assert_eq!(manifest["status"], "error");
    let error = manifest["error"].as_str().unwrap();
    assert!(error.contains("context.db"), "{manifest}");
    assert!(stderr.contains(error), "{stderr}");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
}
