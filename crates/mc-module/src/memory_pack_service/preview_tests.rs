use std::{path::Path, time::Instant};

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};

use super::pack_change_preview;
use crate::memory_profile::{bundled, install, load_chain, sha256, Package};

const PROJECT: &str = "pj-sample";
const AS_OF: u64 = 1_800_000_000_000;
const ROOT: &str = "@cortexkit/memory-base";
const CLEAR_DOMAIN: &str = "@example/domain-clear";
const CONFLICT_DOMAIN: &str = "@example/domain-clear-conflict";
const UNKNOWN_DOMAIN: &str = "@example/domain-clear-unknown";

fn bundled_base() -> Value {
    serde_json::from_str(include_str!("../../profiles/memory-base/ck.json")).unwrap()
}

fn bundled_coding() -> Value {
    serde_json::from_str(include_str!("../../profiles/memory-swe/ck.json")).unwrap()
}

fn recorded_roleless_base() -> Value {
    let mut sample: Value = serde_json::from_str(include_str!(
        "../../testdata/memory-pack-preview-v1/zero.json"
    ))
    .unwrap();
    sample["request"]["manifests"][1].take()
}

fn desk() -> Value {
    serde_json::from_str(include_str!(
        "../../testdata/memory_profile/test-memory-desk/ck.json"
    ))
    .unwrap()
}

fn child(name: &str, parent: &str, range: &str) -> Value {
    json!({
        "schema": "ck-package/v1",
        "kind": "memory-profile",
        "name": name,
        "version": "1.0.0",
        "license": "MIT",
        "source": "https://example.com/pack",
        "summary": "A sample project memory pack.",
        "files": [],
        "requires": {"capabilities": [], "packages": {parent: range}},
        "body": {
            "schema": "mc/memory-profile@1",
            "abstract": false,
            "role": "project",
            "extends": parent,
            "serves": ["@example/domain-project"]
        }
    })
}

fn install_default(name: &str, domain: &str) {
    let mut manifest = child(name, ROOT, "^1");
    manifest["body"]["serves"] = json!([domain]);
    manifest["body"]["default_for"] = json!([domain]);
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let package = Package::decode(&bytes, Default::default()).unwrap();
    install(load_chain(&[bundled::packages()[0].clone(), package]).unwrap());
}

fn database() -> (tempfile::TempDir, Connection) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("context.db");
    crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
    (temp, conn)
}

fn read_only(temp: &tempfile::TempDir) -> Connection {
    Connection::open_with_flags(
        temp.path().join("context.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
}

fn seed(
    conn: &Connection,
    n: u32,
    level: &str,
    owner: &str,
    category: &str,
    status: &str,
    expiry: Option<u64>,
) {
    conn.execute(
        "INSERT INTO memories (level, owner_id, category, origin_category, content,
                               normalized_hash, source_project_id, first_seen_at,
                               created_at, updated_at, last_seen_at, status, expires_at)
         VALUES (?1, ?2, ?3, 'NAMING', ?4, ?4, ?5, 1, 1, 1, 1, ?6, ?7)",
        params![
            level,
            owner,
            category,
            format!("Fact {n}"),
            PROJECT,
            status,
            expiry.map(|ms| i64::try_from(ms).unwrap())
        ],
    )
    .unwrap();
}

fn request(manifests: Vec<Value>) -> Value {
    json!({"schema": 1, "project_id": PROJECT, "manifests": manifests})
}

fn preview(conn: &Connection, manifests: Vec<Value>) -> Value {
    pack_change_preview(conn, &request(manifests), AS_OF).unwrap()
}

fn answer(by_category: &[(&str, u64)]) -> Value {
    json!({
        "schema": 1,
        "op": "memory.pack_change_preview",
        "project_id": PROJECT,
        "as_of_ms": AS_OF,
        "unmaintained": {
            "memories": by_category.iter().map(|(_, count)| count).sum::<u64>(),
            "by_category": by_category.iter().map(|(id, count)| json!({"id": id, "memories": count})).collect::<Vec<_>>(),
        }
    })
}

fn clear_request(domain: Option<&str>) -> Value {
    json!({"schema": 1, "project_id": PROJECT, "clear": {"domain": domain}})
}

fn clear_answer(default: Value, by_category: &[(&str, u64)]) -> Value {
    let mut answer = answer(by_category);
    answer["default"] = default;
    answer
}

fn coding_default(selected_by: &str) -> Value {
    json!({
        "state": "chosen",
        "name": "@cortexkit/memory-swe",
        "version": bundled_coding()["version"],
        "selected_by": selected_by,
    })
}

fn preview_clear(temp: &tempfile::TempDir, domain: Option<&str>) -> Value {
    pack_change_preview(&read_only(temp), &clear_request(domain), AS_OF).unwrap()
}

#[test]
fn clear_without_a_domain_counts_against_the_bundled_coding_default() {
    let (temp, conn) = database();
    seed(&conn, 1, "project", PROJECT, "swe:naming", "active", None);
    seed(
        &conn,
        2,
        "project",
        PROJECT,
        "example:other",
        "active",
        None,
    );
    assert_eq!(
        preview_clear(&temp, None),
        clear_answer(coding_default("bundled_default"), &[("example:other", 1)])
    );
}

#[test]
fn clear_can_choose_the_bundled_pack_as_a_domain_default() {
    let (temp, _) = database();
    assert_eq!(
        preview_clear(&temp, Some("@cortexkit/domain-software")),
        clear_answer(coding_default("domain_default"), &[])
    );
}

#[test]
fn clear_counts_against_the_installed_default_including_inherited_categories() {
    install_default("@example/memory-clear", CLEAR_DOMAIN);
    let (temp, conn) = database();
    seed(
        &conn,
        1,
        "project",
        PROJECT,
        "base:preferences",
        "active",
        None,
    );
    seed(&conn, 2, "project", PROJECT, "swe:naming", "active", None);
    assert_eq!(
        preview_clear(&temp, Some(CLEAR_DOMAIN)),
        clear_answer(
            json!({"state": "chosen", "name": "@example/memory-clear", "version": "1.0.0", "selected_by": "domain_default"}),
            &[("swe:naming", 1)]
        )
    );
}

#[test]
fn an_unresolved_clear_counts_every_active_row_of_the_project_only() {
    let (temp, conn) = database();
    for (id, level, owner, category, status) in [
        (1, "project", PROJECT, "swe:naming", "active"),
        (2, "project", PROJECT, "swe:naming", "permanent"),
        (3, "project", PROJECT, "base:preferences", "active"),
        (4, "project", PROJECT, "base:preferences", "archived"),
        (5, "agent", PROJECT, "swe:naming", "active"),
        (6, "project", "pj-other", "swe:naming", "active"),
    ] {
        seed(&conn, id, level, owner, category, status, None);
    }
    assert_eq!(
        preview_clear(&temp, Some(UNKNOWN_DOMAIN)),
        clear_answer(
            json!({"state": "unresolved"}),
            &[("base:preferences", 1), ("swe:naming", 2)]
        )
    );
}

fn install_conflicting_defaults() {
    install_default("@example/memory-clear-z", CONFLICT_DOMAIN);
    install_default("@example/memory-clear-a", CONFLICT_DOMAIN);
}

#[test]
fn a_conflicting_clear_names_the_sorted_candidates_and_counts_every_category() {
    install_conflicting_defaults();
    let (temp, conn) = database();
    seed(
        &conn,
        1,
        "project",
        PROJECT,
        "base:preferences",
        "active",
        None,
    );
    seed(&conn, 2, "project", PROJECT, "swe:naming", "active", None);
    assert_eq!(
        preview_clear(&temp, Some(CONFLICT_DOMAIN)),
        clear_answer(
            json!({"state": "conflict", "candidates": ["@example/memory-clear-a", "@example/memory-clear-z"]}),
            &[("base:preferences", 1), ("swe:naming", 1)]
        )
    );
}

#[test]
fn a_clear_for_a_project_without_rows_has_a_zero_count() {
    let (temp, _) = database();
    assert_eq!(
        preview_clear(&temp, None),
        clear_answer(coding_default("bundled_default"), &[])
    );
}

#[test]
fn a_clear_uses_the_manifest_forms_exact_expiry_cutoff() {
    let (temp, conn) = database();
    for (id, expiry) in [(1, AS_OF - 1), (2, AS_OF), (3, AS_OF + 1)] {
        seed(
            &conn,
            id,
            "project",
            PROJECT,
            "example:other",
            "active",
            Some(expiry),
        );
    }
    let manifest = preview(&read_only(&temp), vec![bundled_coding(), bundled_base()]);
    assert_eq!(manifest, answer(&[("example:other", 1)]));
    let mut cleared = preview_clear(&temp, None);
    assert_eq!(
        cleared.as_object_mut().unwrap().remove("default"),
        Some(coding_default("bundled_default"))
    );
    assert_eq!(cleared, manifest);
}

#[test]
fn both_clear_and_manifests_are_refused_even_when_one_is_null() {
    for manifests in [Value::Null, json!([bundled_coding(), bundled_base()])] {
        let mut input = clear_request(None);
        input["manifests"] = manifests;
        let error = refuses(input);
        assert_eq!(error.code, "invalid_params");
        assert_eq!(error.detail, Some(json!({"field": "manifests"})));
    }
}

#[test]
fn neither_clear_nor_manifests_is_refused_as_missing_manifests() {
    let error = refuses(json!({"schema": 1, "project_id": PROJECT}));
    assert_eq!(error.code, "invalid_params");
    assert_eq!(error.detail, Some(json!({"field": "manifests"})));
}

#[test]
fn malformed_clear_envelopes_are_refused_with_the_clear_field() {
    for clear in [
        Value::Null,
        json!([]),
        json!("domain"),
        json!({}),
        json!({"domain": false}),
        json!({"domain": ""}),
        json!({"domain": null, "extra": true}),
    ] {
        let error = refuses(json!({"schema": 1, "project_id": PROJECT, "clear": clear}));
        assert_eq!(error.code, "invalid_params");
        assert_eq!(error.detail, Some(json!({"field": "clear"})), "{clear}");
    }
}

#[test]
fn coding_pack_maintains_existing_coding_rows() {
    let (temp, conn) = database();
    seed(&conn, 1, "project", PROJECT, "swe:naming", "active", None);
    seed(
        &conn,
        2,
        "project",
        PROJECT,
        "swe:architecture",
        "permanent",
        None,
    );
    assert_eq!(
        preview(&read_only(&temp), vec![bundled_coding(), bundled_base()]),
        answer(&[])
    );
}

#[test]
fn desk_pack_counts_each_undeclared_category_by_id_in_sorted_order() {
    let (temp, conn) = database();
    for (id, category, status, expiry) in [
        (1, "swe:naming", "active", None),
        (2, "test.desk:people", "active", None),
        (3, "swe:naming", "permanent", None),
        (4, "swe:architecture", "active", Some(AS_OF + 1)),
    ] {
        seed(&conn, id, "project", PROJECT, category, status, expiry);
    }
    assert_eq!(
        preview(&read_only(&temp), vec![desk(), bundled_base()]),
        answer(&[("swe:architecture", 1), ("swe:naming", 2)])
    );
}

#[test]
fn sent_parent_supplies_inherited_categories() {
    let (temp, conn) = database();
    seed(
        &conn,
        1,
        "project",
        PROJECT,
        "base:preferences",
        "active",
        None,
    );
    assert_eq!(
        preview(&read_only(&temp), vec![desk(), bundled_base()]),
        answer(&[])
    );
}

#[test]
fn archived_rows_are_outside_the_count() {
    let (temp, conn) = database();
    seed(&conn, 1, "project", PROJECT, "swe:naming", "archived", None);
    assert_eq!(
        preview(&read_only(&temp), vec![desk(), bundled_base()]),
        answer(&[])
    );
}

#[test]
fn rows_at_or_past_their_expiry_are_outside_the_count() {
    let (temp, conn) = database();
    for (id, expires, status) in [
        (1, AS_OF - 1, "active"),
        (2, AS_OF, "permanent"),
        (3, AS_OF + 1, "active"),
    ] {
        seed(
            &conn,
            id,
            "project",
            PROJECT,
            "swe:naming",
            status,
            Some(expires),
        );
    }
    assert_eq!(
        preview(&read_only(&temp), vec![desk(), bundled_base()]),
        answer(&[("swe:naming", 1)])
    );
}

#[test]
fn only_the_projects_own_project_level_rows_are_counted() {
    let (temp, conn) = database();
    for (id, level, owner) in [
        (1, "workspace", PROJECT),
        (2, "global", PROJECT),
        (3, "agent", PROJECT),
        (4, "project", "pj-other"),
    ] {
        seed(&conn, id, level, owner, "swe:naming", "active", None);
    }
    assert_eq!(
        preview(&read_only(&temp), vec![desk(), bundled_base()]),
        answer(&[])
    );
}

#[test]
fn a_project_without_rows_has_a_zero_count() {
    let (temp, _conn) = database();
    assert_eq!(
        preview(&read_only(&temp), vec![desk(), bundled_base()]),
        answer(&[])
    );
}

#[test]
fn parent_order_does_not_matter_and_unrelated_manifests_are_not_validated() {
    let (temp, conn) = database();
    seed(
        &conn,
        1,
        "project",
        PROJECT,
        "test.desk:people",
        "active",
        None,
    );
    seed(&conn, 2, "project", PROJECT, "swe:naming", "active", None);
    let leaf = child("@example/memory-project", "@test/memory-desk", "^1");
    let db = read_only(&temp);
    for parents in [[desk(), bundled_base()], [bundled_base(), desk()]] {
        assert_eq!(
            preview(
                &db,
                vec![
                    leaf.clone(),
                    json!({"kind": "not-a-pack"}),
                    parents[0].clone(),
                    parents[1].clone()
                ]
            ),
            answer(&[("swe:naming", 1)])
        );
    }
}

#[test]
fn only_the_compatible_sent_version_is_selected() {
    let (temp, _conn) = database();
    let base = bundled_base();
    let mut other = base.clone();
    other["version"] = json!("2.0.0");
    other["kind"] = json!("not-a-pack");
    assert_eq!(
        preview(&read_only(&temp), vec![desk(), other, base]),
        answer(&[])
    );
}

fn refuses(request: Value) -> Refusal {
    // Invalid inputs must be refused before attempting to open a transaction.
    let conn = Connection::open_in_memory().unwrap();
    pack_change_preview(&conn, &request, AS_OF).unwrap_err()
}

fn manifest_refusal(manifests: Vec<Value>, index: usize, reason: &str) {
    let error = refuses(request(manifests));
    assert_eq!(error.code, "manifest_unreadable");
    assert_eq!(
        error.detail,
        Some(json!({"index": index, "reason": reason}))
    );
}

#[test]
fn malformed_manifest_reports_its_index() {
    manifest_refusal(vec![json!(7)], 0, "invalid ck-package/v1 envelope fields");
}

#[test]
fn authoring_manifest_without_files_is_not_a_published_package() {
    let mut source = bundled_coding();
    source.as_object_mut().unwrap().remove("files");
    manifest_refusal(
        vec![source, bundled_base()],
        0,
        "invalid ck-package/v1 envelope fields",
    );
}

#[test]
fn preview_requires_an_array_of_archive_members() {
    let mut proposal = child("@example/memory-project", ROOT, "^1");
    for files in [json!({}), Value::Null, json!("x")] {
        proposal["files"] = files;
        manifest_refusal(
            vec![proposal.clone(), bundled_base()],
            0,
            "invalid archive files list",
        );
    }
}

#[test]
fn preview_checks_inventory_count_before_it_checks_entries() {
    let mut proposal = child("@example/memory-project", ROOT, "^1");
    let mut entries: Vec<_> = (0..36_000)
        .map(|i| json!({"path": format!("prompts/x/{i}.md"), "sha256": "0".repeat(64), "bytes": 1}))
        .collect();
    entries[0]["sha256"] = json!("invalid digest");
    // Both inventories start with an invalid entry. The smaller one fits
    // the encoded byte cap, so only the count check can refuse it early.
    for files in [json!(entries), json!(vec![Value::Null; 1_000])] {
        proposal["files"] = files;
        manifest_refusal(
            vec![proposal.clone(), bundled_base()],
            0,
            "package exceeds catalog size caps",
        );
    }
}

#[test]
fn preview_checks_encoded_size_before_validating_the_body() {
    let mut proposal = child("@example/memory-project", ROOT, "^1");
    proposal["summary"] = json!("x".repeat(65_536));
    proposal["body"]["role"] = json!(7);
    manifest_refusal(
        vec![proposal, bundled_base()],
        0,
        "package exceeds catalog size caps",
    );
}

#[test]
fn preview_validates_archive_declarations_without_having_the_files() {
    let mut proposal = desk();
    proposal["files"][0]["sha256"] = json!("not a checksum");
    manifest_refusal(
        vec![proposal, bundled_base()],
        0,
        "invalid archive member prompts/categories/commitments.historian.md",
    );
    let mut proposal = desk();
    proposal["files"].as_array_mut().unwrap().pop();
    manifest_refusal(
        vec![proposal, bundled_base()],
        0,
        "body references differ from archive members",
    );
}

#[test]
fn wrong_kind_on_the_selected_parent_reports_its_sent_index() {
    let mut base = bundled_base();
    base["kind"] = json!("not-memory-profile");
    manifest_refusal(
        vec![desk(), json!(null), base],
        2,
        "invalid ck-package/v1 envelope",
    );
}

#[test]
fn role_rule_on_the_selected_parent_is_validated_even_when_not_proposed() {
    let mut base = bundled_base();
    base["body"]["role"] = json!(7);
    manifest_refusal(vec![desk(), base], 1, "body.role: expected \"string\"");
}

#[test]
fn non_project_proposals_are_refused_before_resolution() {
    for (role, reason) in [
        ("agent", "an agent pack cannot be a project's memory pack"),
        ("base", "a base pack cannot be a project's memory pack"),
    ] {
        let mut proposal = child("@example/memory-project", ROOT, "^1");
        proposal["body"]["role"] = json!(role);
        manifest_refusal(vec![proposal], 0, reason);
    }
}

#[test]
fn a_missing_parent_does_not_fall_back_to_the_bundled_copy() {
    manifest_refusal(
        vec![desk()],
        0,
        "extends @cortexkit/memory-base was not sent",
    );
}

#[test]
fn a_wrong_root_uses_the_loaders_existing_chain_refusal() {
    let mut base = bundled_base();
    base["name"] = json!("@example/memory-base");
    manifest_refusal(
        vec![
            child("@example/memory-project", "@example/memory-base", "^1"),
            base,
        ],
        1,
        "chain must start at memory-base and have at most four layers",
    );
}

#[test]
fn an_unmatched_parent_version_uses_the_loaders_existing_reason() {
    manifest_refusal(
        vec![child("@example/memory-project", ROOT, "^9"), bundled_base()],
        0,
        "base @cortexkit/memory-base does not satisfy ^9",
    );
}

#[test]
fn duplicate_matching_parents_are_ambiguous_even_when_identical() {
    let base = bundled_base();
    manifest_refusal(
        vec![desk(), base.clone(), base],
        0,
        "profile_chain_invalid: more than one sent manifest matches @cortexkit/memory-base",
    );
}

#[test]
fn preview_enforces_overlay_rules_without_prompt_files() {
    let mut proposal = child("@example/memory-project", ROOT, "^1");
    proposal["body"]["extend"] = json!([{"path": "tasks.example.project:missing.categories", "append": ["base:preferences"]}]);
    manifest_refusal(vec![proposal, bundled_base()], 0, "extend target missing");
}

#[test]
fn preview_checks_resolved_manifest_references_without_prompt_files() {
    let mut proposal = desk();
    proposal["body"]["retention"]["category_ttl_ms"]
        .as_object_mut()
        .unwrap()
        .remove("test.desk:people");
    manifest_refusal(
        vec![proposal, bundled_base()],
        0,
        "category_invalid: missing category_ttl_ms",
    );
}

#[test]
fn bad_envelope_has_no_manifest_index() {
    let mut schema = request(vec![desk(), bundled_base()]);
    schema["schema"] = json!(2);
    for (params, field) in [
        (schema, "schema"),
        (request(vec![]), "manifests"),
        (json!({"schema": 1, "manifests": [7]}), "project_id"),
    ] {
        let error = refuses(params);
        assert_eq!(error.code, "invalid_params");
        assert_eq!(error.detail, Some(json!({"field": field})));
    }
}

#[test]
fn preview_measures_a_five_thousand_row_store() {
    let (temp, mut conn) = database();
    let tx = conn.transaction().unwrap();
    for n in 0..5_000 {
        let category = if n % 2 == 0 {
            "swe:architecture"
        } else {
            "swe:naming"
        };
        seed(&tx, n, "project", PROJECT, category, "active", None);
    }
    tx.commit().unwrap();
    let conn = read_only(&temp);
    let input = request(vec![desk(), bundled_base()]);
    let start = Instant::now();
    let actual = pack_change_preview(&conn, &input, AS_OF).unwrap();
    let elapsed = start.elapsed();
    assert_eq!(
        actual,
        answer(&[("swe:architecture", 2_500), ("swe:naming", 2_500)])
    );
    assert!(conn.is_autocommit());
    assert_eq!(conn.total_changes(), 0);
    eprintln!("5,000 rows, read-only pack change preview: {elapsed:?}");
}

#[test]
fn pack_change_preview_samples() {
    let (temp, store) = database();
    seed(&store, 1, "project", PROJECT, "swe:naming", "active", None);
    seed(&store, 2, "project", PROJECT, "swe:naming", "active", None);
    seed(
        &store,
        3,
        "project",
        PROJECT,
        "swe:architecture",
        "permanent",
        None,
    );
    seed(
        &store,
        4,
        "project",
        PROJECT,
        "example.desk:people",
        "active",
        None,
    );
    let db = read_only(&temp);
    let (empty, _) = database();
    let (inherited, inherited_store) = database();
    seed(
        &inherited_store,
        1,
        "project",
        PROJECT,
        "example.desk:people",
        "active",
        None,
    );

    let desk: Value = serde_json::from_str(
        &desk()
            .to_string()
            .replace("@test/", "@example/")
            .replace("test.desk:", "example.desk:")
            .replace("/test/memory-desk", "/example/memory-desk"),
    )
    .unwrap();
    let project = || child("@example/memory-project", ROOT, "^1");
    // Keep the published requests, including their roleless base, unchanged.
    let base = recorded_roleless_base();
    let mut wrong_root = base.clone();
    wrong_root["name"] = json!("@example/memory-base");
    let mut wrong_kind = project();
    wrong_kind["kind"] = json!("not-memory-profile");
    let mut authoring = project();
    authoring.as_object_mut().unwrap().remove("files");
    let mut bad_schema = request(vec![project(), base.clone()]);
    bad_schema["schema"] = json!(2);
    let mut bad_role = project();
    bad_role["body"]["role"] = json!(7);
    let mut agent_role = project();
    agent_role["body"]["role"] = json!("agent");
    let mut base_role = project();
    base_role["body"]["role"] = json!("base");
    let mut bad_file = desk.clone();
    bad_file["files"][0]["sha256"] = json!("not a checksum");
    let mut missing_file = desk.clone();
    missing_file["files"].as_array_mut().unwrap().pop();
    let mut bad_overlay = project();
    bad_overlay["body"]["extend"] =
        json!([{"path":"tasks.example.project:missing.categories","append":["base:preferences"]}]);
    let mut bad_composition = desk.clone();
    bad_composition["body"]["retention"]["category_ttl_ms"]
        .as_object_mut()
        .unwrap()
        .remove("example.desk:people");
    let mut ignored_version = base.clone();
    ignored_version["version"] = json!("2.0.0");
    // It does not satisfy ^1.0.0 and should not be validated. Give it a
    // synthetic source while keeping the same parent name the child asks for.
    ignored_version["source"] = json!("https://example.com/memory-base");

    let samples = [
        (
            "two-categories",
            request(vec![desk.clone(), base.clone()]),
            &db,
        ),
        (
            "zero",
            request(vec![project(), base.clone()]),
            &read_only(&empty),
        ),
        (
            "inherited",
            request(vec![
                child("@example/memory-project", "@example/memory-desk", "^1"),
                base.clone(),
                desk.clone(),
            ]),
            &read_only(&inherited),
        ),
        (
            "compatible-parent",
            request(vec![desk.clone(), ignored_version, base.clone()]),
            &db,
        ),
        ("malformed", request(vec![json!(7)]), &db),
        ("authoring-manifest", request(vec![authoring]), &db),
        ("wrong-kind", request(vec![wrong_kind]), &db),
        ("bad-role", request(vec![bad_role]), &db),
        ("agent-proposal", request(vec![agent_role]), &db),
        ("base-proposal", request(vec![base_role]), &db),
        ("missing-parent", request(vec![project()]), &db),
        (
            "wrong-root",
            request(vec![
                child("@example/memory-project", "@example/memory-base", "^1"),
                wrong_root,
            ]),
            &db,
        ),
        (
            "incompatible-parent",
            request(vec![
                child("@example/memory-project", ROOT, "^9"),
                base.clone(),
            ]),
            &db,
        ),
        (
            "ambiguous-parent",
            request(vec![project(), base.clone(), base.clone()]),
            &db,
        ),
        (
            "invalid-file-declaration",
            request(vec![bad_file, base.clone()]),
            &db,
        ),
        (
            "missing-file-declaration",
            request(vec![missing_file, base.clone()]),
            &db,
        ),
        ("bad-overlay", request(vec![bad_overlay, base.clone()]), &db),
        ("bad-composition", request(vec![bad_composition, base]), &db),
        ("invalid-schema", bad_schema, &db),
        ("empty-manifests", request(vec![]), &db),
    ];

    let out = std::env::var_os("MC_PACK_PREVIEW_SAMPLES_OUT");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/memory-pack-preview-v1");
    let mut checksums = std::collections::BTreeMap::new();
    for (name, request, db) in samples {
        let response = match pack_change_preview(db, &request, AS_OF) {
            Ok(result) => json!({"result": result}),
            Err(error) => json!({"error": error}),
        };
        let record = json!({"request": request, "response": response});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&record).unwrap());
        let name = format!("{name}.json");
        checksums.insert(name.clone(), sha256(bytes.as_bytes()));
        sample_file(&root, out.as_deref(), &name, &bytes);
    }
    let sums = checksums
        .into_iter()
        .map(|(name, hash)| format!("{hash}  {name}\n"))
        .collect::<String>();
    sample_file(&root, out.as_deref(), "SHA256SUMS", &sums);
}

#[test]
fn pack_change_preview_clear_samples() {
    install_default("@example/memory-clear", CLEAR_DOMAIN);
    install_conflicting_defaults();
    let (temp, store) = database();
    for (id, category, status) in [
        (1, "base:preferences", "active"),
        (2, "swe:naming", "active"),
        (3, "swe:naming", "permanent"),
        (4, "example.desk:people", "active"),
    ] {
        seed(&store, id, "project", PROJECT, category, status, None);
    }
    let db = read_only(&temp);
    let (empty, _) = database();
    let mut both = request(vec![
        child("@example/memory-project", ROOT, "^1"),
        recorded_roleless_base(),
    ]);
    both["clear"] = json!({"domain": null});
    let samples = [
        ("clear-bundled-default", clear_request(None), &db),
        (
            "clear-domain-default",
            clear_request(Some(CLEAR_DOMAIN)),
            &db,
        ),
        ("clear-unresolved", clear_request(Some(UNKNOWN_DOMAIN)), &db),
        ("clear-conflict", clear_request(Some(CONFLICT_DOMAIN)), &db),
        ("clear-zero", clear_request(None), &read_only(&empty)),
        ("clear-both-forms", both, &db),
        (
            "clear-neither-form",
            json!({"schema": 1, "project_id": PROJECT}),
            &db,
        ),
        (
            "clear-malformed",
            json!({"schema": 1, "project_id": PROJECT, "clear": {"domain": ""}}),
            &db,
        ),
    ];

    let testdata = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let root = testdata.join("memory-pack-preview-v1.1");
    let out = std::env::var_os("MC_PACK_PREVIEW_SAMPLES_OUT");
    let mut checksums = std::collections::BTreeMap::new();
    // Keep every original sample exactly as published, including its formatting.
    for entry in std::fs::read_dir(testdata.join("memory-pack-preview-v1")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
            continue;
        }
        let bytes = std::fs::read_to_string(&path).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        checksums.insert(name.to_owned(), sha256(bytes.as_bytes()));
        sample_file(&root, out.as_deref(), name, &bytes);
    }
    assert_eq!(checksums.len(), 20);
    for (name, request, db) in samples {
        let response = match pack_change_preview(db, &request, AS_OF) {
            Ok(result) => json!({"result": result}),
            Err(error) => json!({"error": error}),
        };
        let record = json!({"request": request, "response": response});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&record).unwrap());
        let name = format!("{name}.json");
        checksums.insert(name.clone(), sha256(bytes.as_bytes()));
        sample_file(&root, out.as_deref(), &name, &bytes);
    }
    let sums = checksums
        .into_iter()
        .map(|(name, hash)| format!("{hash}  {name}\n"))
        .collect::<String>();
    sample_file(&root, out.as_deref(), "SHA256SUMS", &sums);
}

fn sample_file(root: &Path, out: Option<&std::ffi::OsStr>, name: &str, expected: &str) {
    if let Some(out) = out {
        let out = Path::new(out);
        std::fs::create_dir_all(out).unwrap();
        std::fs::write(out.join(name), expected).unwrap();
    } else {
        let file = root.join(name);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            expected,
            "{file:?}"
        );
    }
}
#[test]
fn preview_accepts_a_proposal_with_a_title() {
    let (_temp, conn) = database();
    let proposal = child("@example/memory-project", ROOT, "^1");
    let plain = preview(&conn, vec![proposal.clone(), bundled_base()]);
    let mut titled = proposal;
    titled["title"] = json!("A display name");
    assert_eq!(preview(&conn, vec![titled, bundled_base()]), plain);
}

#[test]
fn preview_refuses_a_proposal_with_a_bad_title() {
    let mut proposal = child("@example/memory-project", ROOT, "^1");
    proposal["title"] = json!("a\u{202e}b");
    manifest_refusal(vec![proposal, bundled_base()], 0, "invalid title");
}
#[test]
fn preview_refuses_a_proposal_with_a_version_past_the_safe_integer() {
    let mut proposal = child("@example/memory-project", ROOT, "^1");
    proposal["version"] = json!("9007199254740992.0.0");
    manifest_refusal(
        vec![proposal, bundled_base()],
        0,
        "invalid ck-package/v1 envelope",
    );
}

#[test]
fn preview_refuses_a_proposal_with_a_range_past_the_safe_integer() {
    let mut proposal = child("@example/memory-project", ROOT, "^1");
    proposal["requires"]["packages"][ROOT] = json!("^9007199254740992.0.0");
    manifest_refusal(
        vec![proposal, bundled_base()],
        0,
        "invalid requires version range",
    );
}
#[test]
fn preview_accepts_a_proposal_with_a_forked_from() {
    let (_temp, conn) = database();
    let proposal = child("@example/memory-project", ROOT, "^1");
    let plain = preview(&conn, vec![proposal.clone(), bundled_base()]);
    let mut forked = proposal;
    forked["forked_from"] = json!({"name": "@example/memory-upstream", "version": "1.2.3"});
    assert_eq!(preview(&conn, vec![forked, bundled_base()]), plain);
}

#[test]
fn preview_refuses_a_proposal_with_a_bad_forked_from() {
    let mut proposal = child("@example/memory-project", ROOT, "^1");
    proposal["forked_from"] =
        json!({"name": "@example/memory-upstream", "version": "9007199254740992.0.0"});
    manifest_refusal(
        vec![proposal, bundled_base()],
        0,
        "invalid forked_from.version",
    );
}
