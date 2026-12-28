use std::path::{Path, PathBuf};

use cortexkit_agent_identity::{ProjectPack, ProjectPackDependency};
use serde_json::json;

use crate::memory_context::*;
use crate::memory_profile::resolve;
use crate::summary::prompts::SummaryPrompts;
use cortexkit_project_identity::{Presence, RefusalCode};
use cortexkit_role_compaction::read::SessionRef;
use serde_json::Value;

const CONTEXT: &str = "memory-context-v1";
const PACK: &str = "memory-pack-v1";
const OLD: &str = "pre-1.4";
const NEW: &str = "v1.4";
const NO_DOCUMENT: &str = "nodoc";

const SHARED_PACK_FILES: &[&str] = &[
    "agent-part-via-persona.json",
    "no-project.json",
    "project-pack-set-blocked.json",
    "project-pack-set-local.json",
    "project-pack-set-missing.json",
    "project-pack-unset.json",
];

const NEW_PACK_FILES: &[&str] = &[
    "project-pack-v1.4-certified.json",
    "project-pack-v1.4-third-party.json",
    "project-pack-v1.4-unresolved.json",
];

fn exchanges(version: &str, group: &str, file: &str) -> Vec<Value> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let set = match (version, group) {
        (NO_DOCUMENT, CONTEXT) => root.join("entorhinal-memory-context-v1.4"),
        (NO_DOCUMENT, PACK) => root.join("entorhinal-memory-pack-v1.8"),
        _ => root.join("entorhinal-memory").join(version).join(group),
    };
    let path = set.join(file);
    let bytes = std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let rows: Vec<_> = serde_json::from_slice(&bytes).unwrap();
    assert!(!rows.is_empty(), "{}", path.display());
    rows
}

fn decode<T: ContextReply>(reply: &Value) -> ContextAnswer<T> {
    decode_reply(&serde_json::to_vec(reply).unwrap())
}

fn session(reply: &Value) -> SessionContext {
    match decode(reply) {
        ContextAnswer::Answer(answer) => answer,
        other => panic!("session reply did not decode: {other:?}; {reply}"),
    }
}

fn project(version: &str) -> ContextAnswer<ProjectContext> {
    let rows = exchanges(version, CONTEXT, "context-project.json");
    // The agentless project has no domain, so its default is the coding pack.
    let project = decode(&rows[2]["reply"]);
    assert!(matches!(project, ContextAnswer::Answer(_)));
    project
}

#[test]
fn both_releases_decode_every_recorded_context_reply() {
    for version in [OLD, NEW] {
        let additions = if version == NEW { NEW_PACK_FILES } else { &[] };
        assert_recorded_context_replies(version, additions);
    }
}

fn assert_recorded_context_replies(version: &str, additional_packs: &[&str]) {
    for exchange in exchanges(version, CONTEXT, "context-project.json") {
        assert_eq!(exchange["op"], "context.project");
        assert!(
            matches!(
                decode::<ProjectContext>(&exchange["reply"]),
                ContextAnswer::Answer(_)
            ),
            "{version}: {exchange}"
        );
    }
    for file in ["context-session.json", "context-session-populated.json"] {
        for exchange in exchanges(version, CONTEXT, file) {
            assert_eq!(exchange["op"], "context.session");
            let reply = &exchange["reply"];
            if reply["code"] == "gone" {
                assert!(
                    matches!(
                        decode::<SessionContext>(reply),
                        ContextAnswer::Refused {
                            code: RefusalCode::Gone,
                            ..
                        }
                    ),
                    "{version}/{file}: {exchange}"
                );
            } else {
                session(reply);
            }
        }
    }
    for file in SHARED_PACK_FILES.iter().chain(additional_packs) {
        for exchange in exchanges(version, PACK, file) {
            assert_eq!(exchange["op"], "context.session");
            let reply = &exchange["reply"];
            session(reply);
            assert_eq!(
                reply["result"].get("project_pack").is_some(),
                *file != "no-project.json"
            );
        }
    }
}

#[test]
fn memory_recordings_without_document_decode() {
    assert_recorded_context_replies(NO_DOCUMENT, NEW_PACK_FILES);

    let rows = exchanges(NO_DOCUMENT, PACK, "cutover.json");
    let mut project_replies = 0;
    let mut session_replies = 0;
    for exchange in rows {
        let reply = &exchange["reply"];
        let pack = match exchange["op"].as_str().unwrap() {
            "context.project" => {
                assert!(reply["result"].get("document").is_none());
                let ContextAnswer::Answer(project) = decode::<ProjectContext>(reply) else {
                    panic!("cutover project reply did not decode: {exchange}");
                };
                project_replies += 1;
                project.project_pack
            }
            "context.session" => {
                session_replies += 1;
                session(reply).project_pack
            }
            "project.get_pack" => continue,
            other => panic!("unexpected cutover method: {other}"),
        };
        let Presence::Present(ProjectPack::Set { pack, .. }) = pack else {
            panic!("expected a set cutover pack: {exchange}");
        };
        assert_eq!(pack.name, "@example/project-memory");
    }
    assert_eq!((project_replies, session_replies), (4, 4));
}

fn remove_pack_metadata(reply: &mut Value) {
    if let Some(pins) = reply["result"]["pins"].as_array_mut() {
        for pin in pins {
            pin.as_object_mut().unwrap().remove("publisher");
        }
    }
    if let Some(record) = reply["result"]
        .get_mut("project_pack")
        .and_then(Value::as_object_mut)
    {
        record.remove("dependencies");
        if let Some(pack) = record.get_mut("pack").and_then(Value::as_object_mut) {
            pack.remove("publisher");
        }
    }
}

fn compare_contexts(old: &Value, new: &Value, label: &str) {
    let installed = crate::memory_profile::installed();
    let old = resolve(
        &project(OLD),
        &ContextAnswer::Answer(session(old)),
        &installed,
    );
    let mut new = resolve(
        &project(NEW),
        &ContextAnswer::Answer(session(new)),
        &installed,
    );
    assert_eq!(
        SummaryPrompts::for_context(Some(&old)).unwrap(),
        SummaryPrompts::for_context(Some(&new)).unwrap(),
        "historian prompts: {label}"
    );
    assert_eq!(
        crate::app_read::memory_packs(Some(&old)),
        crate::app_read::memory_packs(Some(&new)),
        "app pack projection: {label}"
    );
    assert_eq!(
        crate::memory_levels::Authority::from_context(&old),
        crate::memory_levels::Authority::from_context(&new),
        "memory write authority: {label}"
    );
    if let Some(pin) = new.profile.pin.as_mut().and_then(Value::as_object_mut) {
        pin.remove("publisher");
    }
    assert_eq!(old, new, "resolved context: {label}");
}

#[test]
fn pack_metadata_does_not_change_resolution_prompts_or_authority() {
    for (group, file) in SHARED_PACK_FILES
        .iter()
        .map(|&file| (PACK, file))
        .chain([(CONTEXT, "context-session.json")])
    {
        let old = exchanges(OLD, group, file);
        let new = exchanges(NEW, group, file);
        assert_eq!(old.len(), new.len(), "{file}");
        for (old, new) in old.iter().zip(&new) {
            assert_eq!(old["request"], new["request"], "{file}");
            compare_contexts(&old["reply"], &new["reply"], file);
        }
    }

    // None of the paired recordings has `publisher.first_party: true`.
    // Compare each new recording to the same reply without the new members.
    let certified = exchanges(NEW, PACK, NEW_PACK_FILES[0]);
    assert_eq!(
        certified[0]["reply"]["result"]["project_pack"]["pack"]["publisher"]["first_party"],
        true
    );
    for file in NEW_PACK_FILES {
        for exchange in exchanges(NEW, PACK, file) {
            let reply = &exchange["reply"];
            let mut older_shape = reply.clone();
            remove_pack_metadata(&mut older_shape);
            compare_contexts(&older_shape, reply, file);
        }
    }
}

#[test]
fn unresolved_dependencies_stay_absent_and_a_resolved_empty_closure_stays_present() {
    fn dependencies(reply: &SessionContext) -> Option<&[ProjectPackDependency]> {
        let Presence::Present(ProjectPack::Set { dependencies, .. }) = &reply.project_pack else {
            panic!("expected a set project pack");
        };
        dependencies.as_deref()
    }

    let unresolved = exchanges(NEW, PACK, "project-pack-v1.4-unresolved.json");
    let reply = session(&unresolved[0]["reply"]);
    // Absent means the closure has not been resolved on this computer.
    assert!(dependencies(&reply).is_none());

    let certified = exchanges(NEW, PACK, "project-pack-v1.4-certified.json");
    let mut empty = certified[0]["reply"].clone();
    empty["result"]["project_pack"]["dependencies"] = json!([]);
    let reply = session(&empty);
    assert_eq!(dependencies(&reply), Some([].as_slice()));

    empty["result"]["project_pack"]["dependencies"] = Value::Null;
    assert_eq!(
        decode::<SessionContext>(&empty),
        ContextAnswer::NotAnswering
    );
}

#[test]
fn an_unrelated_unknown_member_still_does_not_answer() {
    for version in [OLD, NEW] {
        let projects = exchanges(version, CONTEXT, "context-project.json");
        let mut reply = projects[0]["reply"].clone();
        assert!(matches!(
            decode::<ProjectContext>(&reply),
            ContextAnswer::Answer(_)
        ));
        reply["result"]["not_a_context_member"] = json!(true);
        assert_eq!(
            decode::<ProjectContext>(&reply),
            ContextAnswer::NotAnswering
        );

        let sessions = exchanges(version, CONTEXT, "context-session.json");
        let mut reply = sessions[0]["reply"].clone();
        session(&reply);
        reply["result"]["pins"][0]["not_a_pin_member"] = json!(true);
        assert_eq!(
            decode::<SessionContext>(&reply),
            ContextAnswer::NotAnswering
        );
    }

    let rows = exchanges(NEW, PACK, "project-pack-v1.4-certified.json");
    let mut reply = rows[0]["reply"].clone();
    reply["result"]["project_pack"]["pack"]["publisher"]["first_party"] = json!(false);
    assert_eq!(
        decode::<SessionContext>(&reply),
        ContextAnswer::NotAnswering
    );
}

#[test]
fn the_stored_raw_memory_pin_preserves_the_publisher_object() {
    let rows = exchanges(NEW, CONTEXT, "context-session.json");
    let reply = &rows[0]["reply"];
    let installed = crate::memory_profile::installed();
    let context = resolve(
        &project(NEW),
        &ContextAnswer::Answer(session(reply)),
        &installed,
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    store.keep_memory_context(&SessionRef::new("runner", "mock", "pin"), context);
    let row: String = rusqlite::Connection::open(path)
        .unwrap()
        .query_row("SELECT context FROM memory_contexts", [], |row| row.get(0))
        .unwrap();
    let mut stored: Value = serde_json::from_str(&row).unwrap();
    let publisher = &reply["result"]["pins"][0]["publisher"];
    assert!(publisher.is_object());
    assert_eq!(
        stored["profile"]["pin"]
            .as_object_mut()
            .unwrap()
            .remove("publisher")
            .as_ref(),
        Some(publisher)
    );
    let old = exchanges(OLD, CONTEXT, "context-session.json");
    let old_context = resolve(
        &project(OLD),
        &ContextAnswer::Answer(session(&old[0]["reply"])),
        &installed,
    );
    assert_eq!(stored, serde_json::to_value(&old_context).unwrap());
    if let Some(path) = std::env::var_os("MC_RECORD_PUBLISHER_PIN_ROW") {
        let path = PathBuf::from(path);
        std::fs::write(&path, row).unwrap();
        std::fs::write(
            path.with_extension("legacy.json"),
            serde_json::to_string(&old_context).unwrap(),
        )
        .unwrap();
    }
}

/// The project's own pack record (`project_pack`) does not choose a chat's
/// pack yet: that needs the record on every route, also the agentless one,
/// whose `context.project` read does not carry it, or two chats of one
/// project could get different packs. Until then a session answer whose
/// record names another pack still resolves the project's default, here the
/// built-in software pack. Deliberate; change it only together with applying
/// the record on every route.
#[test]
fn a_project_pack_record_does_not_choose_the_chats_pack_yet() {
    let mut reply = exchanges(NEW, PACK, "project-pack-v1.4-certified.json")[0]["reply"].clone();
    let record = &mut reply["result"]["project_pack"];
    record["pack"]["name"] = json!("@example/project-memory");
    record["pack"]["manifest_sha256"] =
        json!("57c0106e5484715cbe37fbd078b2ce8f78e259335c04305d592253bf209d384f");
    record["dependencies"] = json!([]);
    let session = ContextAnswer::Answer(session(&reply));
    let context = resolve(&project(NEW), &session, &[]);
    assert_eq!(context.profile.state, "resolved");
    assert_eq!(
        context.profile.name.as_deref(),
        Some("@cortexkit/memory-swe")
    );
    assert_eq!(
        context.profile.resolution.as_deref(),
        Some("bundled_default")
    );
    assert!(context.profile.pin.is_none());
}
