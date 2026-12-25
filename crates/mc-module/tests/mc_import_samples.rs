use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use mc_module::import::{wire::*, IMPORT_PROJECTS, OPS};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn directory() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-import-v1")
}

/// `import.projects` came later and has a folder of its own.
fn projects_directory() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-import-projects-v2")
}

fn sample(name: &str) -> String {
    let directory = if name.starts_with("projects.") || name.starts_with("project.old_projects.") {
        projects_directory()
    } else {
        directory()
    };
    fs::read_to_string(directory.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn round_trip<T: DeserializeOwned + Serialize>(name: &str) -> T {
    let bytes = sample(name);
    let frame: T = serde_json::from_str(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut encoded = serde_json::to_string_pretty(&frame).expect("frame serializes");
    encoded.push('\n');
    assert_eq!(encoded, bytes, "{name}");
    frame
}

const PROJECTS_REPLIES: &[&str] = &[
    "projects.reply.json",
    "projects.listing_unavailable.reply.json",
    "projects.without_folder.reply.json",
    "projects.store_none.reply.json",
    "projects.store_unreadable.reply.json",
    "projects.empty.reply.json",
];

const PROJECT_BY_ID_REQUEST: &str = "project.old_projects.request.json";
const PROJECT_BY_ID_REPLY: &str = "project.old_projects.done.reply.json";

const REPLIES: &[&str] = &[
    "scan.reply.json",
    "scan.listing_unavailable.reply.json",
    "check.reply.json",
    "project.running.reply.json",
    "project.done.reply.json",
    "run.running.reply.json",
    "run.done.reply.json",
];

// Causes identify distinct refusals even when the code alone is the same.
const REFUSALS: &[(&str, &[&str])] = &[
    ("invalid_params", &["scan", "check", "project", "run"]),
    ("caller_forbidden", &["scan", "check", "project", "run"]),
    ("not_permitted", &["check", "project", "run"]),
    (
        "store_unavailable.split_missing",
        &["check", "project", "run"],
    ),
    ("store_unavailable.unreadable", &["check", "project", "run"]),
    ("store_unavailable.snapshot_failed", &["project", "run"]),
    ("store_unavailable.migration_failed", &["project", "run"]),
    ("busy", &["scan", "check", "project", "run"]),
    ("request_conflict", &["project", "run"]),
    ("chat_held", &["run"]),
    ("not_found", &["check", "run"]),
    ("already_imported", &["check", "run"]),
    ("chat_retired", &["check", "run"]),
    ("target_exists", &["run"]),
    ("folder_key_unavailable", &["project"]),
    ("list_unreadable", &["run"]),
    ("numbers_mismatch", &["run"]),
    ("list_mismatch.ordinal_unanchored", &["run"]),
    ("list_mismatch.renumber_conflict", &["run"]),
    ("list_mismatch.invalid_messages", &["run"]),
    ("list_mismatch.not_at_newest", &["run"]),
    ("list_mismatch.order_differs", &["run"]),
    ("list_mismatch.added_row_first", &["run"]),
    ("list_mismatch.ordinal_unmapped", &["run"]),
    ("list_mismatch.interior_gap", &["run"]),
    ("list_mismatch.pi_alignment_fallback", &["run"]),
    ("list_mismatch.mixed_history_overlap", &["run"]),
    ("list_mismatch.omp_offset_conflict", &["run"]),
    ("list_mismatch.opencode1_order_unavailable", &["run"]),
];

#[test]
fn import_samples_round_trip_through_the_wire_types() {
    for method in OPS {
        let op = method.strip_prefix("import.").unwrap();
        let request = round_trip::<Request>(&format!("{op}.request.json"));
        assert_eq!(serde_json::to_value(request).unwrap()["method"], method);
    }
    round_trip::<Reply<ScanReply>>("scan.reply.json");
    let unavailable = round_trip::<Reply<ScanReply>>("scan.listing_unavailable.reply.json").result;
    assert_eq!(unavailable.opencode1_chats, None);
    for name in PROJECTS_REPLIES {
        let reply = round_trip::<Reply<ProjectsReply>>(name).result;
        for project in reply.projects {
            assert!(project.folders.contains(&project.folder), "{name}");
            assert!(project
                .missing_folders
                .iter()
                .chain(&project.unreachable_folders)
                .all(|folder| project.folders.contains(folder)));
            assert!(project
                .missing_folders
                .iter()
                .all(|folder| !project.unreachable_folders.contains(folder)));
        }
        for project in reply.projects_without_folder {
            assert!(project
                .missing_folders
                .iter()
                .chain(&project.unreachable_folders)
                .all(|folder| project.folders.contains(folder)));
            assert!(project
                .missing_folders
                .iter()
                .all(|folder| !project.unreachable_folders.contains(folder)));
        }
    }
    let Request::Project(by_id) = round_trip::<Request>(PROJECT_BY_ID_REQUEST) else {
        panic!("{PROJECT_BY_ID_REQUEST} must be an import.project request");
    };
    assert!(by_id.folders.is_empty() && !by_id.old_projects.is_empty());
    assert!(matches!(
        round_trip::<Reply<ProjectReply>>(PROJECT_BY_ID_REPLY).result,
        WorkReply::Done { .. }
    ));
    round_trip::<Reply<CheckReply>>("check.reply.json");
    assert!(matches!(
        round_trip::<Reply<ProjectReply>>("project.running.reply.json").result,
        WorkReply::Running { .. }
    ));
    assert!(matches!(
        round_trip::<Reply<ProjectReply>>("project.done.reply.json").result,
        WorkReply::Done { .. }
    ));
    assert!(matches!(
        round_trip::<Reply<RunReply>>("run.running.reply.json").result,
        WorkReply::Running { .. }
    ));
    let WorkReply::Done { done } = round_trip::<Reply<RunReply>>("run.done.reply.json").result
    else {
        panic!("run.done.reply.json must show a finished import");
    };
    assert!(
        done.view.verify(),
        "the sealed view must verify on a runner"
    );
    assert_eq!(
        (
            done.tags_left_out,
            done.tags_unresolved,
            done.alignment_warnings
        ),
        (2, 1, 3)
    );

    for &(kind, ops) in REFUSALS {
        for op in ops {
            let refusal = round_trip::<Refusal>(&format!("{op}.refusal.{kind}.json"));
            let refusal = serde_json::to_value(refusal).unwrap();
            if let Some((code, cause)) = kind.split_once('.') {
                assert_eq!(refusal["code"], code);
                assert_eq!(refusal["detail"]["cause"], cause);
            } else {
                assert_eq!(refusal["code"], kind);
            }
        }
    }
}

#[test]
fn import_samples_manifest_covers_exactly_the_contract_samples() {
    let mut expected = BTreeSet::new();
    for method in OPS.into_iter().filter(|method| *method != IMPORT_PROJECTS) {
        let op = method.strip_prefix("import.").unwrap();
        expected.insert(format!("{op}.request.json"));
    }
    expected.extend(REPLIES.iter().map(|name| (*name).to_owned()));
    for &(kind, ops) in REFUSALS {
        expected.extend(ops.iter().map(|op| format!("{op}.refusal.{kind}.json")));
    }
    assert_manifest(&directory(), &expected);

    let expected = [
        "projects.request.json",
        PROJECT_BY_ID_REQUEST,
        PROJECT_BY_ID_REPLY,
    ]
    .iter()
    .chain(PROJECTS_REPLIES)
    .map(|name| (*name).to_owned())
    .collect();
    assert_manifest(&projects_directory(), &expected);
}

#[test]
fn import_scan_samples_decode_to_the_wire_types() {
    let testdata = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let common = [
        "scan.reply.json",
        "scan.opencode2_unavailable.reply.json",
        "scan.opencode1_only.reply.json",
    ];
    for (version, extra) in [
        ("mc-import-scan-v3", None),
        (
            "mc-import-scan-v4",
            Some("scan.opencode1_listed.reply.json"),
        ),
    ] {
        let directory = testdata.join(version);
        let mut names = BTreeSet::new();
        for name in common.into_iter().chain(extra) {
            let text = fs::read_to_string(directory.join(name)).unwrap();
            let reply: Reply<ScanReply> = serde_json::from_str(&text).unwrap();
            assert!(
                reply.result.listings.harnesses.is_some(),
                "{version}/{name}"
            );
            names.insert(name.to_owned());
        }
        assert_manifest(&directory, &names);
    }

    let directory = testdata.join("mc-import-scan-v5");
    let name = "scan.old_projects.reply.json";
    let text = fs::read_to_string(directory.join(name)).unwrap();
    let reply: Reply<ScanReply> = serde_json::from_str(&text).unwrap();
    assert!(reply
        .result
        .chats
        .iter()
        .any(|chat| chat.old_projects.len() == 2));
    assert_manifest(&directory, &BTreeSet::from([name.to_owned()]));
}

fn assert_manifest(directory: &Path, expected: &BTreeSet<String>) {
    let json_files: BTreeSet<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json"))
        .collect();
    assert_eq!(&json_files, expected);

    let manifest = fs::read_to_string(directory.join("SHA256SUMS")).unwrap();
    let mut checksums = BTreeMap::new();
    for line in manifest.lines() {
        let (hash, name) = line.split_once("  ").expect("SHA-256 and filename");
        assert!(
            checksums.insert(name.to_owned(), hash).is_none(),
            "duplicate {name}"
        );
    }
    assert!(
        checksums.keys().eq(expected.iter()),
        "manifest must cover each sample exactly once"
    );
    for (name, hash) in checksums {
        let bytes = fs::read(directory.join(&name)).unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), hash, "{name}");
    }
}

#[test]
fn import_requests_refuse_unknown_members_and_invalid_params() {
    let assert_invalid = |body: &[u8]| {
        let error = Request::decode(body).expect_err("invalid frame decoded");
        assert_eq!(error.code, "invalid_params");
        assert!(matches!(
            serde_json::from_value::<Refusal>(serde_json::to_value(error).unwrap()).unwrap(),
            Refusal::InvalidParams { .. }
        ));
    };
    for method in OPS {
        let op = method.strip_prefix("import.").unwrap();
        let sample = sample(&format!("{op}.request.json"));
        Request::decode(sample.as_bytes()).unwrap();
        let value: Value = serde_json::from_str(&sample).unwrap();
        for path in ["", "/params"] {
            let mut mutated = value.clone();
            mutated.pointer_mut(path).unwrap()["unexpected"] = json!(true);
            assert_invalid(&serde_json::to_vec(&mutated).unwrap());
        }
    }

    let run: Value = serde_json::from_str(&sample("run.request.json")).unwrap();
    for (field, invalid) in [
        ("/params/source/unexpected", json!(true)),
        ("/params/destination/unexpected", json!(true)),
        ("/params/list/unexpected", json!(true)),
        ("/params/list/served_by", json!("source")),
        ("/params/list/sha256", json!("ABC")),
        ("/params/agent_id", json!("")),
    ] {
        let mut mutated = run.clone();
        let (parent, field) = field.rsplit_once('/').unwrap();
        mutated.pointer_mut(parent).unwrap()[field] = invalid;
        assert_invalid(&serde_json::to_vec(&mutated).unwrap());
    }
    assert_invalid(br#"{"method":"import.scan","params":{"limit":1,"limit":2}}"#);

    // A check needs only the import and the source, so a caller can run it
    // before the project's Fonso exists. Callers that still send the project
    // and agent are accepted, and an agent id that is sent must not be empty.
    let check: Value = serde_json::from_str(&sample("check.request.json")).unwrap();
    assert_eq!(check["params"].as_object().unwrap().len(), 2);
    let mut older = check.clone();
    older["params"]["project_id"] = json!("pj-example");
    older["params"]["agent_id"] = json!("agent-example");
    let Request::Check(params) = Request::decode(&serde_json::to_vec(&older).unwrap()).unwrap()
    else {
        panic!("wrong method");
    };
    assert_eq!(
        (params.project_id.as_deref(), params.agent_id.as_deref()),
        (Some("pj-example"), Some("agent-example"))
    );
    older["params"]["agent_id"] = json!("");
    assert_invalid(&serde_json::to_vec(&older).unwrap());
}

#[test]
fn import_scan_checks_limit_and_both_listing_positions() {
    let decode = |params: Value| {
        Request::decode(
            &serde_json::to_vec(&json!({"method":"import.scan", "params":params})).unwrap(),
        )
    };
    for (params, limit) in [
        (json!({}), 200),
        (json!({"limit":1}), 1),
        (json!({"limit":500}), 500),
    ] {
        let Request::Scan(params) = decode(params).unwrap() else {
            unreachable!()
        };
        assert_eq!(params.effective_limit(), limit);
    }
    for limit in [
        json!(-1),
        json!(0),
        json!(501),
        json!(2.5),
        json!("200"),
        Value::Null,
    ] {
        assert!(
            decode(json!({"limit": limit})).is_err(),
            "accepted limit {limit}"
        );
    }
    let cursor = |text: &str| format!("mci1.{}", URL_SAFE_NO_PAD.encode(text));
    assert!(decode(json!({"cursor": null})).is_err());
    for malformed in [
        "".into(),
        "not-an-import-cursor".into(),
        "mci1.!!!".into(),
        cursor(r#"{"thalamus":{"state":"start"}}"#),
        cursor(
            r#"{"thalamus":{"state":"start","cursor":"old"},"model_runner":{"state":"exhausted"}}"#,
        ),
        cursor(r#"{"thalamus":{"state":"after"},"model_runner":{"state":"start"}}"#),
        cursor(r#"{"thalamus":{"state":"start"},"model_runner":{"state":"pending"}}"#),
    ] {
        let error = decode(json!({"cursor": malformed})).expect_err("accepted a malformed cursor");
        assert_eq!(error.code, "invalid_params");
    }
}

#[test]
fn import_replies_and_refusals_do_not_ignore_unknown_members() {
    let mut scan: Value = serde_json::from_str(&sample("scan.reply.json")).unwrap();
    scan["result"]["chats"][2]["imported"]["unexpected"] = json!(0);
    assert!(serde_json::from_value::<Reply<ScanReply>>(scan).is_err());

    let mut scan: Value = serde_json::from_str(&sample("scan.reply.json")).unwrap();
    scan["result"]
        .as_object_mut()
        .unwrap()
        .remove("opencode1_chats");
    assert!(serde_json::from_value::<Reply<ScanReply>>(scan).is_err());

    let mut run: Value = serde_json::from_str(&sample("run.done.reply.json")).unwrap();
    run["result"]["done"]["unexpected"] = json!(0);
    assert!(serde_json::from_value::<Reply<RunReply>>(run).is_err());

    let mut running: Value = serde_json::from_str(&sample("project.running.reply.json")).unwrap();
    running["result"]["done"] = json!({});
    assert!(serde_json::from_value::<Reply<ProjectReply>>(running).is_err());

    for invalid in [
        json!({"code":"busy","message":"busy","detail":{"retry_after_ms":1,"extra":false}}),
        json!({"code":"caller_forbidden","message":"forbidden","detail":{}}),
        json!({"code":"list_mismatch","message":"no match","detail":{"cause":"unlisted"}}),
    ] {
        assert!(
            serde_json::from_value::<Refusal>(invalid.clone()).is_err(),
            "accepted {invalid}"
        );
    }
}
