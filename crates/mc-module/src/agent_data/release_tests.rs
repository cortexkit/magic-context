use super::*;
use crate::agent_data::Service;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[path = "journal_shape_tests.rs"]
mod journal_shape_tests;

// Copy of the strict reader from before archives were added. Cut and Moving
// did not change; the old session and tombstone shapes are pinned here.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LegacyJournal {
    format: String,
    #[serde(default)]
    cuts: BTreeMap<String, journal_file::Cut>,
    #[serde(default)]
    sessions: Vec<LegacySession>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LegacySession {
    runner: String,
    harness: String,
    session: String,
    #[serde(default)]
    moving: Option<journal_file::Moving>,
    #[serde(default)]
    released: Option<LegacyReleased>,
    #[serde(default)]
    baseline: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LegacyReleased {
    cut: String,
    holder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holder_box: Option<String>,
}

const ARCHIVE: &str = "112233445566778899aabbccddeeff00";
const OTHER_ARCHIVE: &str = "00ffeeddccbbaa998877665544332211";

fn archive_params(cut: &str, names: &[&str], archive: &str) -> Value {
    let mut params = cut_params(cut, names);
    params["archive"] = json!(archive);
    params
}

async fn request(
    service: &Service,
    f: &Fixture,
    method: &str,
    params: Value,
) -> Result<Vec<u8>, ErrorBody> {
    let body = serde_json::to_vec(&json!({"method": method, "params": params})).unwrap();
    service.handle(&f.module, ENTORHINAL, &body).await
}

#[tokio::test]
async fn with_archive_writes_off_no_op_can_record_an_archive_release() {
    use cortexkit_role_agent_data::{Op, REQUIRED_OPS};

    let f = Fixture::new();
    let path = journal_file::path(&f.db);
    let release = cortexkit_role_agent_data::ops::RELEASE;
    let params = archive_params(CUT, &["s1"], ARCHIVE);
    // The pinned describe reply says whether this build should admit a new
    // archive request as far as the step machine, regardless of what the
    // service actually advertises or which default the constructor picks.
    let declared: Value = serde_json::from_str(include_str!(
        "../../testdata/mc-agent-data-samples-v4/service-describe-runner-reply.json"
    ))
    .unwrap();
    let refusal = request(&Service::new(true), &f, release, params.clone())
        .await
        .unwrap_err();
    if declared.get("archive") == Some(&json!(true)) {
        assert_eq!(refusal.code, RefusalCode::CutUnknown);
    } else {
        assert_archive_writes_off(refusal);
    }
    let service = Service::with_archive_releases(true, false);
    assert_archive_writes_off(
        request(&service, &f, release, params.clone())
            .await
            .unwrap_err(),
    );
    assert!(!path.exists(), "a refused unknown cut records nothing");

    exported(&f, CUT, "s1").await;
    let before = std::fs::read(&path).unwrap();

    for &method in REQUIRED_OPS.iter() {
        let params = match Op::from_method(method).unwrap() {
            Op::Describe => json!({"archive": ARCHIVE}),
            Op::Busy => json!({"refs": refs(&["s1"]), "archive": ARCHIVE}),
            _ => archive_params(CUT, &["s1"], ARCHIVE),
        };
        let refusal = request(&service, &f, method, params).await.unwrap_err();
        assert_eq!(refusal.code, RefusalCode::InvalidRequest, "{method}");
        if method == release {
            assert_archive_writes_off(refusal);
        }
        assert_eq!(std::fs::read(&path).unwrap(), before, "{method}");
    }
    assert_eq!(f.status(CUT).await, "exported");
    assert_eq!(f.moving("s1"), Some((CUT.into(), MovingState::Frozen)));
    assert_eq!(f.released("s1"), None);

    f.release(CUT, &["s1"], "mac-b", Some(BOX)).await.unwrap();
    let before = std::fs::read(&path).unwrap();
    let refusal = request(&service, &f, release, params).await.unwrap_err();
    assert_eq!(refusal.code, RefusalCode::IdReused);
    assert_eq!(f.status(CUT).await, "released");
    assert_eq!(std::fs::read(path).unwrap(), before);
}

fn assert_archive_writes_off(refusal: ErrorBody) {
    assert_eq!(refusal.code, RefusalCode::InvalidRequest);
    assert_eq!(
        refusal.message,
        "This build of ck-mc does not accept archive releases."
    );
}

#[tokio::test]
async fn rollback_replays_an_archive_release_from_the_journal_without_reopening_the_writer() {
    let f = Fixture::new();
    exported(&f, CUT, "s1").await;
    let params = archive_params(CUT, &["s1"], ARCHIVE);
    let method = cortexkit_role_agent_data::ops::RELEASE;
    let writer = Service::with_archive_releases(true, true);
    let first = request(&writer, &f, method, params.clone()).await.unwrap();
    assert_eq!(first, br#"{"enforced":true}"#);

    let path = journal_file::path(&f.db);
    let before = std::fs::read(&path).unwrap();
    let Fixture { module, db, _dir } = f;
    drop(module);
    // A restart reloads the durable receipt; no runner or store is needed
    // to answer a repeat, and neither a replay nor a refusal changes disk.
    let f = Fixture {
        module: Module::with_journal(
            Mover::default(),
            Settings::default(),
            None,
            None,
            Arc::new(Journal::load(path.clone())),
            true,
        ),
        db,
        _dir,
    };
    let reader = Service::with_archive_releases(true, false);
    assert_eq!(request(&reader, &f, method, params).await.unwrap(), first);
    for different in [
        archive_params(CUT, &["s1"], OTHER_ARCHIVE),
        json!({"cutId": CUT, "refs": refs(&["s1"]), "holder": "mac-b", "holderBox": BOX}),
    ] {
        let refusal = request(&reader, &f, method, different).await.unwrap_err();
        assert_eq!(refusal.code, RefusalCode::IdReused);
    }
    assert_eq!(f.status(CUT).await, "released");
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[tokio::test]
async fn archive_release_refuses_bad_steps_and_ref_sets_like_move_release() {
    let f = Fixture::new();
    seed(&f.conn(), "s1", "content");
    f.bind("s1");
    let service = Service::with_archive_releases(true, true);
    let release = |names: &'static [&'static str]| {
        request(
            &service,
            &f,
            "agent_data.release",
            archive_params(CUT, names, ARCHIVE),
        )
    };
    assert_eq!(
        release(&["s1"]).await.unwrap_err().code,
        RefusalCode::CutUnknown
    );

    f.prepare(CUT, &["s1"]).await.unwrap();
    let refused = release(&["s1"]).await.unwrap_err();
    assert_eq!(refused.code, RefusalCode::InvalidState);
    assert_eq!(refused.detail, Some(json!({"step": "prepared"})));

    f.export(CUT, &["s1"]).await.unwrap();
    let path = journal_file::path(&f.db);
    let before = std::fs::read(&path).unwrap();
    let refused = release(&["missing"]).await.unwrap_err();
    assert_eq!(refused.code, RefusalCode::InvalidState);
    assert_eq!(
        refused.detail,
        Some(json!({"step": "exported", "refs": refs(&["s1"])}))
    );
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[tokio::test]
async fn archive_release_is_durable_and_repeats_only_the_same_target() {
    let f = Fixture::new();
    seed(&f.conn(), "s1", "content");
    f.bind("s1");
    f.prepare(CUT, &["s1"]).await.unwrap();
    f.export(CUT, &["s1"]).await.unwrap();
    exported(&f, OTHER_CUT, "s2").await;
    let service = Service::with_archive_releases(true, true);
    let release = |params| request(&service, &f, "agent_data.release", params);
    let moved = f
        .release(OTHER_CUT, &["s2"], "mac-b", Some(BOX))
        .await
        .unwrap();
    let archive = archive_params(CUT, &["s1"], ARCHIVE);

    // The coordinator may already have moved the agent's registration, so
    // release works from the prepared sessions instead of resolving refs again.
    f.module.inner.client.bindings.lock().unwrap().remove("s1");
    let first = release(archive.clone()).await.unwrap();
    assert_eq!(first, br#"{"enforced":true}"#);
    assert_eq!(serde_json::from_slice::<Value>(&first).unwrap(), moved);
    assert_eq!(f.status(CUT).await, "released");
    assert_eq!(f.moving("s1"), None);
    assert!(!source::cut_folder(&f.db, CUT).exists());
    let rows: i64 = f
        .conn()
        .query_row(
            "SELECT count(*) FROM compartments WHERE session_id = 's1' AND harness = 'pi'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        rows, 2,
        "release hides the old copy without deleting its rows"
    );
    assert_eq!(facts(&f.conn(), "pub-s1"), [reserved(0, CUT), applied(1)]);

    let path = journal_file::path(&f.db);
    let before = std::fs::read(&path).unwrap();
    let on_disk: Value = serde_json::from_slice(&before).unwrap();
    assert_eq!(
        on_disk["sessions"][0]["released"],
        json!({
            "cut": CUT, "holder": "", "archive": ARCHIVE,
        })
    );
    let reloaded = Journal::load(path.clone());
    assert!(reloaded.contents().is_some());
    assert_eq!(reloaded.gate().check(&key("other")), Ok(()));
    let gated = reloaded.gate().check(&key("s1")).unwrap_err();
    assert_eq!(gated.code, SESSION_MOVED);
    assert_eq!(gated.detail, Some(json!({"archive": ARCHIVE})));
    let app = f
        .module
        .app_request(
            "session_data.read",
            json!({"session": key("s1"), "section": "meta"}),
        )
        .await
        .unwrap_err();
    assert_eq!(app.code, gated.code);
    assert_eq!(
        app.detail,
        Some(json!({"archive": ARCHIVE, "session": key("s1")}))
    );

    assert_eq!(release(archive).await.unwrap(), first);
    for params in [
        archive_params(CUT, &["s1"], OTHER_ARCHIVE),
        json!({"cutId": CUT, "refs": refs(&["s1"]), "holder": "mac-b", "holderBox": BOX}),
        archive_params(OTHER_CUT, &["s2"], ARCHIVE),
    ] {
        let refused = release(params).await.unwrap_err();
        assert_eq!(refused.code, RefusalCode::IdReused);
    }
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[tokio::test]
async fn move_release_journal_matches_the_legacy_bytes() {
    let f = Fixture::new();
    seed(&f.conn(), "s1", "content");
    f.bind("s1");
    f.prepare(CUT, &["s1"]).await.unwrap();
    f.export(CUT, &["s1"]).await.unwrap();
    assert_eq!(
        f.release(CUT, &["s1"], "mac-b", Some(BOX)).await.unwrap(),
        json!({"enforced": true})
    );
    let bytes = std::fs::read(journal_file::path(&f.db)).unwrap();
    let contents = f.module.journal().contents().unwrap();
    let marked = contents
        .session(RUNNER, HARNESS, "s1")
        .unwrap()
        .baseline
        .as_deref()
        .unwrap();
    let raw = &contents.cuts[CUT].prepared[0].body;
    assert!(matches!(
        snapshot::BaselineForm::of_saved(Some(marked)),
        snapshot::BaselineForm::ProjectNeutral
    ));
    let token = format!("\"baseline\": \"{marked}\"");
    let body = std::str::from_utf8(&bytes).unwrap();
    assert_eq!(body.matches(&token).count(), 1);
    let with_legacy_baseline = body.replacen(&token, &format!("\"baseline\": \"{raw}\""), 1);
    let old = include_str!("../../testdata/agent-data-legacy-move-journal.json");
    // Schema 120 changes the snapshot header and hence its digest, but no
    // other current journal bytes should differ from the legacy witness.
    let expected = old.replace("context.db/119", "context.db/120").replace(
        "3b7990fab921039df430dfa91de863ef262e297c8323d55497526bdbe09a444f",
        "af6cfbf7dd9a60bb1f1e8ede734bbc3e9dd1fd996585065f504df7ec63b02f5e",
    );
    assert_eq!(with_legacy_baseline, expected);
    let legacy: LegacyJournal = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(serde_json::to_vec_pretty(&legacy).unwrap(), bytes);
    let refused = f.module.journal().gate().check(&key("s1")).unwrap_err();
    assert_eq!(refused.code, SESSION_MOVED);
    assert_eq!(refused.detail, Some(json!({"holder": BOX})));
    assert_eq!(
        refused.message,
        format!("Session pi/s1 was moved to computer {BOX} by agent-data cut {CUT} and is no longer served here.")
    );
}
