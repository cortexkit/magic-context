use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{json, Value};

use super::*;
use crate::memory_profile::{ContextAnswer, ProjectContext, SessionContext};

const BASE_MANIFEST_SHA256: &str =
    "73664eea4721db0cfdd5be7165450392e401456ce7541d68be04766f9d2bbd20";
const SWE_MANIFEST_SHA256: &str =
    "f761d5abf435d4e45d14ad417553b5842f55910e8d66db32115f1a8c13f2629f";

fn legal_package() -> Package {
    let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../mc-module"))
        .join("testdata/memory_profile/acme-memory-legal");
    let ck = std::fs::read(root.join("ck.json")).unwrap();
    let env: Value = serde_json::from_slice(&ck).unwrap();
    let files = list(&env, "files")
        .iter()
        .map(|f| {
            let name = text(f, "path");
            (name.into(), std::fs::read(root.join(name)).unwrap())
        })
        .collect();
    Package::decode(&ck, files).unwrap()
}

fn legal() -> Profile {
    load_chain(&[bundled::packages()[0].clone(), legal_package()]).unwrap()
}

#[test]
fn compiled_packs_keep_their_turn_two_prompt_bytes() {
    use crate::memory_profile::summary_prompts::SummaryPrompts;

    let before = include_bytes!("../../../mc-module/testdata/two-pass/turn-two-default.md");
    // memory-base is abstract, so render its inherited turn-two document
    // through a project pack that supplies no turn-two sections.
    for (name, profile) in [
        ("memory-base", legal()),
        ("memory-swe", bundled::swe().unwrap()),
    ] {
        let rendered = SummaryPrompts::from_profile(&profile)
            .unwrap()
            .turn_two(&[4, 9]);
        assert_eq!(rendered.as_bytes(), before, "{name}");
    }
}

const CHECKS: &str = "   - Is this a commitment the user has not completed?\n   - Is this an appointment with a date?\n";

fn legal_with_decision_checks(id: &str, position: Value) -> Result<Profile> {
    let mut package = legal_package();
    let path = "prompts/historian/turn-two/decision-checks.md";
    package.files.insert(path.into(), CHECKS.as_bytes().into());
    package.env["files"].as_array_mut().unwrap().push(json!({
        "path": path, "bytes": CHECKS.len(), "sha256": sha256(CHECKS.as_bytes()),
    }));
    let mut section = json!({"id": id, "file": path});
    section
        .as_object_mut()
        .unwrap()
        .extend(position.as_object().unwrap().clone());
    package.env["body"]["prompts"]["historian/turn-two"] = json!({"sections": [section]});
    let package = Package::decode(&serde_json::to_vec(&package.env).unwrap(), package.files)?;
    load_chain(&[bundled::packages()[0].clone(), package])
}

#[test]
fn decision_checks_replace_only_the_domain_checks() {
    use crate::memory_profile::summary_prompts::{SummaryPrompts, WorkspaceRule};

    let default = SummaryPrompts::from_profile(&legal()).unwrap();
    let expected = |prompt: String| {
        let mut edited = prompt;
        for prefix in [
            "   - What settles it:",
            "   - Is it a hypothesis,",
            "   - Would it still apply to the next, different task?",
            "   If it is an accepted decision",
        ] {
            let start = edited.find(prefix).expect(prefix);
            let end = start + edited[start..].find('\n').unwrap() + 1;
            edited.replace_range(start..end, "");
        }
        let abstain = "   If any check fails, the action is `abstain`.";
        let at = edited.find(abstain).unwrap();
        edited.insert_str(at, CHECKS);
        edited
    };
    let workspace = WorkspaceRule {
        name: "Household".into(),
        projects: vec!["Calendar".into(), "Errands".into()],
    };
    for position in [json!({"after": "decisions"}), json!({"before": "task"})] {
        let profile = legal_with_decision_checks("decision-checks", position).unwrap();
        let prompts = SummaryPrompts::from_profile(&profile).unwrap();
        for rule in [None, Some(&workspace)] {
            assert_eq!(
                prompts.turn_two_in(&[4, 9], rule),
                expected(default.turn_two_in(&[4, 9], rule)),
            );
        }
        assert_eq!(prompts.system, default.system);
        assert_eq!(prompts.turn_one, default.turn_one);
    }
}

#[test]
fn the_loader_still_refuses_an_unknown_section_override() {
    let refusal =
        legal_with_decision_checks("unknown-checks", json!({"override": true})).unwrap_err();
    assert_eq!(refusal.code, "override_not_allowed");
    assert_eq!(refusal.detail, "unknown section override");
}

#[test]
fn decision_checks_are_refused_if_the_frame_slot_is_missing() {
    let profile =
        legal_with_decision_checks("decision-checks", json!({"after": "decisions"})).unwrap();
    let name = "historian/turn-two.decisions";
    let slot = "⟦decision-checks⟧";
    let (_, frame) = frames::resolve(FRAMES, name).unwrap();
    let marker = format!("{slot}\n");
    assert_eq!(frame.matches(&marker).count(), 1);
    let incomplete = frame.replace(&marker, "");
    let refusal = render(&profile, "historian/turn-two", &[(name, &incomplete)]).unwrap_err();
    assert_eq!(refusal.code, "prompt_invalid");
    assert_eq!(refusal.detail, format!("{name}: missing slot {slot}"));
}

#[test]
fn historian_system_has_one_own_messages_rule_after_boundary_rules() {
    use crate::memory_profile::summary_prompts::SummaryPrompts;

    let general = r#"Each compartment describes only what happens in its own messages, from its first message to its last. The chunk often shows what happens next: a decision, a result, an approval, a delivery, a reply. That belongs to the compartment whose messages contain it, never to an earlier one, even when both serve the same objective.

Check every outcome before you write it. Find the message that shows it happened (the result itself, the user's confirmation) and note its number. If that number is after the compartment's last message, do one of two things: move the compartment's end to include that message, when the work continues to it without a change of objective; or leave the outcome out of this compartment and write it in the compartment that contains its message. The earlier compartment then ends where its messages end: "the draft was reviewed and accepted; sending it came next", not "sent the final draft". The same holds for any detail you first read after the compartment's last message: a number, a name, a result, a user's confirmation."#;
    let software = r#"Each compartment describes only what happens in its own messages, from its first message to its last. The chunk often shows what happens next: a commit, a deployment, a rebuild, a test result, an approval, a reply. That belongs to the compartment whose messages contain it, never to an earlier one, even when both serve the same objective.

Check every outcome before you write it. Find the message that shows it happened (the commit's hash, the green run, the user's confirmation) and note its number. If that number is after the compartment's last message, do one of two things: move the compartment's end to include that message, when the work continues to it without a change of objective; or leave the outcome out of this compartment and write it in the compartment that contains its message. The earlier compartment then ends where its messages end: "the fix was reviewed and accepted; committing it came next", not "committed the fix as 402da53644". The same holds for any detail you first read after the compartment's last message: a number, a name, a result, a user's confirmation."#;
    let heading = "### A compartment holds only its own messages";
    let general_boundary = "leave the unfinished portion out and report its first message index in `<unprocessed_from>`.";
    let software_boundary = "Never write `0` or the last covered index in that case.";

    // The base is abstract; a project profile that inherits its boundary section renders it.
    let inherited = SummaryPrompts::from_profile(&legal()).unwrap();
    let swe = SummaryPrompts::bundled();
    for (pack, system, boundary, rule, other_rule) in [
        (
            "memory-base",
            &inherited.system,
            general_boundary,
            general,
            software,
        ),
        (
            "memory-swe",
            &swe.system,
            software_boundary,
            software,
            general,
        ),
    ] {
        assert_eq!(system.matches(heading).count(), 1, "{pack}");
        assert_eq!(system.matches(rule).count(), 1, "{pack}");
        assert!(!system.contains(other_rule), "{pack}");
        assert!(
            system.contains(&format!("{boundary}\n\n{heading}\n\n{rule}\n\n---")),
            "{pack}: the rule should follow the last boundary rule"
        );
    }
}

/// The voice section's line that the attempts rule follows in both packs.
pub(super) const U_LINE_RULE: &str = "The `U:` line convention already keeps the user's voice distinct; your prose around it is *yours*, in the first person.";

/// The rule that keeps a refused or failed call from being summarized as done.
pub(super) const ATTEMPTS_RULE: &str = r#"**Attempts are not outcomes.** A tool call or a request is an attempt. Write that something happened (paused, merged, placed, sent, fixed) only when its result or a later line shows it did. When the result says busy, refused, denied, failed or an error, or a later line says it didn't take, write that instead: "I tried to pause the campaign; it answered busy, so it kept running." This holds at every tier. Condensing may drop an attempt, but never turns it into a success."#;

#[test]
fn historian_system_has_one_attempts_rule_after_the_u_line_rule() {
    use crate::memory_profile::summary_prompts::SummaryPrompts;

    // The base is abstract; a project profile that inherits its voice section renders it.
    let inherited = SummaryPrompts::from_profile(&legal()).unwrap();
    let swe = SummaryPrompts::bundled();
    for (pack, system) in [
        ("memory-base", &inherited.system),
        ("memory-swe", &swe.system),
    ] {
        assert_eq!(system.matches(ATTEMPTS_RULE).count(), 1, "{pack}");
        assert_eq!(system.matches(U_LINE_RULE).count(), 1, "{pack}");
        assert!(
            system.contains(&format!(
                "{U_LINE_RULE}\n\n{ATTEMPTS_RULE}\n\nCross-tier rules:\n"
            )),
            "{pack}: the rule should follow the U: line rule and precede the cross-tier rules"
        );
    }
}

#[test]
fn vendored_bytes_match_every_checksum() {
    fn walk(root: &Path, path: &Path, paths: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, paths);
            } else if path.file_name().unwrap() != "SHA256SUMS" {
                paths.insert(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .replace('\\', "/"),
                );
            }
        }
    }
    for dir in ["profiles", "frames", "testdata/memory_profile"] {
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../mc-module")).join(dir);
        let mut covered = BTreeSet::new();
        for line in std::fs::read_to_string(root.join("SHA256SUMS"))
            .unwrap()
            .lines()
        {
            let (digest, path) = line.split_once("  ").unwrap();
            assert!(covered.insert(path.to_owned()), "duplicate checksum {path}");
            assert_eq!(
                sha256(&std::fs::read(root.join(path)).unwrap()),
                digest,
                "{dir}/{path}"
            );
        }
        let mut actual = BTreeSet::new();
        walk(&root, &root, &mut actual);
        assert_eq!(covered, actual, "checksum list is exhaustive for {dir}");
    }
}

#[test]
fn bundled_folders_hold_publish_members_and_only_the_named_legacy_prompts() {
    use std::collections::BTreeMap;

    fn check_folder(root: &Path, dir: &Path, expected: &mut BTreeMap<&Path, &[u8]>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                assert!(
                    expected.keys().any(|file| file.starts_with(relative)),
                    "unexpected publish directory: {path:?}"
                );
                check_folder(root, &path, expected);
            } else {
                assert!(kind.is_file(), "not a regular publish file: {path:?}");
                let embedded = expected
                    .remove(relative)
                    .unwrap_or_else(|| panic!("unexpected publish file: {path:?}"));
                assert_eq!(
                    std::fs::read(&path).unwrap().as_slice(),
                    embedded,
                    "{path:?}"
                );
            }
        }
    }

    let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../mc-module")).join("profiles");
    let identities = [
        ("memory-base", "1.2.2", BASE_MANIFEST_SHA256),
        ("memory-swe", "1.3.2", SWE_MANIFEST_SHA256),
    ];
    assert_eq!(bundled::packages().len(), identities.len());
    for (package, (folder, version, manifest_sha256)) in bundled::packages().iter().zip(identities)
    {
        // Decoding the compiled bytes has already checked each declared member's
        // length and SHA-256. Match the directory to those bytes, not a second include.
        let declared: BTreeSet<_> = list(&package.env, "files")
            .iter()
            .map(|entry| text(entry, "path"))
            .collect();
        assert_eq!(declared, package.files.keys().map(String::as_str).collect());
        let mut expected = BTreeMap::from([(Path::new("ck.json"), package.ck_bytes.as_slice())]);
        expected.extend(
            package
                .files
                .iter()
                .map(|(name, bytes)| (Path::new(name), bytes.as_slice())),
        );
        if folder == "memory-swe" {
            let legacy = &legacy_swe_packages()[1];
            for path in [
                "prompts/dreamer/map-memories/system.md",
                "prompts/dreamer/map-memories/user.md",
                "prompts/dreamer/verify/system.md",
                "prompts/dreamer/verify/user.diff-evidence.md",
                "prompts/dreamer/verify-broad/user.md",
            ] {
                assert!(expected
                    .insert(Path::new(path), &legacy.files[path])
                    .is_none());
            }
        }
        let dir = root.join(folder);
        check_folder(&dir, &dir, &mut expected);
        assert!(
            expected.is_empty(),
            "missing publish files in {dir:?}: {:?}",
            expected.keys()
        );
        let reported = bundled::pin_manifest_digest(package);
        assert_eq!(
            sha256(&std::fs::read(dir.join("ck.json")).unwrap()),
            reported
        );
        assert_eq!(
            reported, manifest_sha256,
            "{folder} {version} must not change after publication"
        );
    }
}

#[test]
fn review_common_files_member_not_an_array() {
    let packages = bundled::packages();
    let child = json!({
        "schema": "ck-package/v1",
        "kind": "memory-profile",
        "name": "@example/memory-project",
        "version": "1.0.0",
        "license": "MIT",
        "source": "https://example.com/pack",
        "summary": "A sample project memory pack.",
        "files": [],
        "requires": {"capabilities": [], "packages": {"@cortexkit/memory-base": "^1"}},
        "body": {
            "schema": "mc/memory-profile@1",
            "abstract": false,
            "extends": "@cortexkit/memory-base",
            "serves": ["@example/domain-project"],
            "default_for": ["@example/domain-project"]
        }
    });
    for files in [json!([]), json!({}), Value::Null, json!("x")] {
        let mut env = child.clone();
        env["files"] = files.clone();
        let profile = Package::decode(&serde_json::to_vec(&env).unwrap(), Default::default())
            .and_then(|pkg| load_chain(&[packages[0].clone(), pkg]))
            .unwrap_or_else(|error| panic!("files={files}: {error:?}"));
        assert_eq!(profile.name, "@example/memory-project");
    }

    let mut env = packages[1].env.clone();
    env["files"] = json!({});
    let refusal = Package::decode(
        &serde_json::to_vec(&env).unwrap(),
        packages[1].files.clone(),
    )
    .unwrap_err();
    assert_eq!(refusal.code, "body_ref_missing");
    assert_eq!(refusal.detail, "archive members differ from files");
}

#[test]
fn bundled_packages_load_and_base_cannot_be_an_agent() {
    let packages = bundled::packages();
    assert_eq!(packages.len(), 2);
    assert_eq!(
        load_chain(&packages[..1]).unwrap_err().code,
        "profile_chain_invalid"
    );
    let profile = load_chain(packages).unwrap();
    assert_eq!(
        profile.digest,
        "5d4160fa647eadc2a256fac87272f646366a8bb855a0988084b2fdbe65529a49"
    );
    assert_eq!(list(&profile.body, "categories").len(), 12);
    let mut facts: Vec<_> = list(&profile.body, "categories")
        .iter()
        .filter(|c| c["stream"] == "fact")
        .collect();
    facts.sort_by_key(|c| c["render_order"].as_i64().unwrap());
    assert_eq!(
        facts.iter().map(|c| text(c, "tag")).collect::<Vec<_>>(),
        [
            "PROJECT_RULES",
            "ARCHITECTURE",
            "CONSTRAINTS",
            "CONFIG_VALUES",
            "NAMING"
        ]
    );
}

#[test]
fn every_writer_tag_has_its_effective_category() {
    let p = bundled::swe().unwrap();
    for (tag, id) in [
        ("PROJECT_RULES", "swe:project-rules"),
        ("ARCHITECTURE", "swe:architecture"),
        ("CONSTRAINTS", "swe:constraints"),
        ("CONFIG_VALUES", "swe:config-values"),
        ("NAMING", "swe:naming"),
    ] {
        assert_eq!(p.effective_category(tag), Some(id), "{tag}");
    }
    assert_eq!(p.effective_category("unmapped"), None);
    // The profile no longer names the older tags. A row stored under one
    // still resolves to the id the store upgrade froze for it: this is the
    // persisted id lookup, not a write the session may still make under it.
    let authority =
        crate::memory_levels::Authority::from_context(&outcome(None, vec![], &[])).unwrap();
    for (tag, id) in [
        ("USER_DIRECTIVES", "swe:project-rules"),
        ("USER_PREFERENCES", "swe:project-rules"),
        ("CONFIG_DEFAULTS", "swe:config-values"),
        ("ARCHITECTURE_DECISIONS", "swe:architecture"),
        ("ENVIRONMENT", "swe:config-values"),
        ("WORKFLOW_RULES", "swe:project-rules"),
        ("KNOWN_ISSUES", "swe:constraints"),
    ] {
        assert_eq!(p.effective_category(tag), None, "{tag}");
        assert_eq!(
            crate::memory_levels::category_id(tag, Some(&authority)),
            id,
            "{tag}"
        );
    }
}

#[test]
fn the_profile_still_knows_its_older_names() {
    let older: Vec<String> =
        crate::memory_categories::Categories::of_profile(&bundled::swe().unwrap())
            .older()
            .map(str::to_owned)
            .collect();
    assert_eq!(
        older,
        [
            "ARCHITECTURE_DECISIONS",
            "CONFIG_DEFAULTS",
            "ENVIRONMENT",
            "KNOWN_ISSUES",
            "USER_DIRECTIVES",
            "USER_PREFERENCES",
            "WORKFLOW_RULES"
        ]
    );
}

#[test]
fn prompt_section_override_preserves_inherited_condition() {
    let profile = bundled::swe().unwrap();
    let section = list(&profile.body["prompts"]["historian/system"], "sections")
        .iter()
        .find(|s| s["id"] == "facts-general-rules")
        .unwrap();
    assert_eq!(section["requires"], "fact_categories");
    assert_eq!(section["_from"], "@cortexkit/memory-swe");
}

#[test]
fn envelope_rejects_version_build_metadata() {
    let mut packages = bundled::packages().to_vec();
    packages[1].env["version"] = "1.0.0+build".into();
    assert_eq!(
        load_chain(&packages).unwrap_err().code,
        "profile_schema_invalid"
    );
}

/// A pack carrying the optional display-only title loads with the same
/// outcome as the pack without one: the merged profile is identical.
#[test]
fn an_optional_title_loads_like_the_pack_without_one() {
    let packages = bundled::packages();
    let plain = load_chain(packages).unwrap();
    // ASCII, one byte, and multi-byte titles of exactly 64 bytes.
    let titles = [
        "A display name".to_owned(),
        "x".to_owned(),
        "\u{e9}".repeat(32),
        format!("{} \u{e9}", "a".repeat(61)),
    ];
    assert_eq!(titles[2].len(), 64);
    assert_eq!(titles[3].len(), 64);
    for title in titles {
        let mut env = packages[1].env.clone();
        env["title"] = title.clone().into();
        let package = Package::decode(
            &serde_json::to_vec(&env).unwrap(),
            packages[1].files.clone(),
        )
        .unwrap_or_else(|error| panic!("title {title:?}: {error:?}"));
        let profile = load_chain(&[packages[0].clone(), package]).unwrap();
        assert_eq!(profile.body, plain.body, "title {title:?}");
        assert_eq!(profile.name, plain.name, "title {title:?}");
        assert_eq!(profile.version, plain.version, "title {title:?}");
        assert_eq!(profile.role, plain.role, "title {title:?}");
    }
}

/// Anything but a 1 to 64 byte display string is refused as
/// `profile_schema_invalid`, with a message naming `title`.
#[test]
fn a_bad_title_is_refused() {
    let cases: Vec<(&str, Value)> = vec![
        ("empty", json!("")),
        ("65 bytes", json!("x".repeat(65))),
        ("66 bytes multi-byte", json!("\u{e9}".repeat(33))),
        ("leading space", json!(" padded")),
        ("trailing space", json!("padded ")),
        ("newline", json!("a\nb")),
        (
            "65 bytes of the same multi-byte text",
            json!(format!("{} \u{e9}", "a".repeat(62))),
        ),
        ("null byte", json!("a\u{0000}b")),
        ("del", json!("a\u{007f}b")),
        ("next line", json!("a\u{0085}b")),
        ("line separator", json!("a\u{2028}b")),
        ("paragraph separator", json!("a\u{2029}b")),
        ("arabic letter mark", json!("a\u{061c}b")),
        ("left-to-right mark", json!("a\u{200e}b")),
        ("right-to-left mark", json!("a\u{200f}b")),
        ("left-to-right embedding", json!("a\u{202a}b")),
        ("right-to-left override", json!("a\u{202e}b")),
        ("pop directional formatting", json!("a\u{202c}b")),
        ("left-to-right isolate", json!("a\u{2066}b")),
        ("first strong isolate", json!("a\u{2068}b")),
        ("pop directional isolate", json!("a\u{2069}b")),
        ("number", json!(7)),
        ("boolean", json!(true)),
        ("null", Value::Null),
        ("array", json!(["a display name"])),
        ("object", json!({"text": "a display name"})),
    ];
    for (name, title) in cases {
        let mut env = bundled::packages()[1].env.clone();
        env["title"] = title.clone();
        let refusal = Package::decode(
            &serde_json::to_vec(&env).unwrap(),
            bundled::packages()[1].files.clone(),
        )
        .unwrap_err();
        assert_eq!(refusal.code, "profile_schema_invalid", "{name}: {title:?}");
        assert!(
            refusal.detail.contains("title"),
            "{name}: {title:?} refused without naming title: {:?}",
            refusal.detail
        );
    }
}

/// A pack carrying the optional publisher-claimed fork attribution loads
/// with the same outcome as the pack without one: the merged body, name,
/// version and role are identical, so the attribution never enters a
/// prompt or a reply. The profile digest still differs: it pins the
/// manifest bytes, and a manifest carrying the attribution has other bytes.
#[test]
fn an_optional_forked_from_loads_like_the_pack_without_one() {
    let packages = bundled::packages();
    let plain = load_chain(packages).unwrap();
    for forked_from in [
        json!({"name": "@acme/memory-upstream", "version": "1.2.3"}),
        json!({"name": "@acme/memory-upstream", "version": "9007199254740991.0.0"}),
        json!({"name": "@acme/memory-upstream", "version": "1.0.0-alpha.1"}),
    ] {
        let mut env = packages[1].env.clone();
        env["forked_from"] = forked_from.clone();
        let package = Package::decode(
            &serde_json::to_vec(&env).unwrap(),
            packages[1].files.clone(),
        )
        .unwrap_or_else(|error| panic!("forked_from {forked_from:?}: {error:?}"));
        let profile = load_chain(&[packages[0].clone(), package]).unwrap();
        assert_eq!(profile.body, plain.body, "forked_from {forked_from:?}");
        assert_eq!(profile.name, plain.name, "forked_from {forked_from:?}");
        assert_eq!(
            profile.version, plain.version,
            "forked_from {forked_from:?}"
        );
        assert_eq!(profile.role, plain.role, "forked_from {forked_from:?}");
        // The digest pins the manifest bytes, so a manifest carrying the
        // attribution is a different pin: same profile, other bytes.
        assert_ne!(profile.digest, plain.digest, "forked_from {forked_from:?}");
    }
}

/// Anything but exactly a package name and an in-bounds version is refused
/// as `profile_schema_invalid`, with a message naming `forked_from`.
#[test]
fn a_bad_forked_from_is_refused() {
    let cases: Vec<(&str, Value)> = vec![
        ("missing version", json!({"name": "@acme/memory-upstream"})),
        ("missing name", json!({"version": "1.2.3"})),
        ("empty", json!({})),
        (
            "unknown member",
            json!({"name": "@acme/memory-upstream", "version": "1.2.3", "reason": "why"}),
        ),
        (
            "bad name",
            json!({"name": "not-a-package", "version": "1.2.3"}),
        ),
        ("empty name", json!({"name": "", "version": "1.2.3"})),
        (
            "name of another shape",
            json!({"name": "@ACME/memory-upstream", "version": "1.2.3"}),
        ),
        (
            "bad version",
            json!({"name": "@acme/memory-upstream", "version": "not-a-version"}),
        ),
        (
            "version past the safe integer",
            json!({"name": "@acme/memory-upstream", "version": "9007199254740992.0.0"}),
        ),
        (
            "minor past the safe integer",
            json!({"name": "@acme/memory-upstream", "version": "0.9007199254740992.0"}),
        ),
        (
            "patch past the safe integer",
            json!({"name": "@acme/memory-upstream", "version": "0.0.9007199254740992"}),
        ),
        (
            "version with build metadata",
            json!({"name": "@acme/memory-upstream", "version": "1.0.0+build"}),
        ),
        ("name number", json!({"name": 7, "version": "1.2.3"})),
        (
            "version number",
            json!({"name": "@acme/memory-upstream", "version": 7}),
        ),
        ("null", Value::Null),
        ("string", json!("@acme/memory-upstream")),
        ("array", json!(["@acme/memory-upstream"])),
    ];
    for (name, forked_from) in cases {
        let mut env = bundled::packages()[1].env.clone();
        env["forked_from"] = forked_from.clone();
        let refusal = Package::decode(
            &serde_json::to_vec(&env).unwrap(),
            bundled::packages()[1].files.clone(),
        )
        .unwrap_err();
        assert_eq!(
            refusal.code, "profile_schema_invalid",
            "{name}: {forked_from:?}"
        );
        assert!(
            refusal.detail.contains("forked_from"),
            "{name}: {forked_from:?} refused without naming forked_from: {:?}",
            refusal.detail
        );
    }
}

/// Every Amendment 14 `forked_from` vector decodes through the module's real
/// manifest reader with the vector's outcome: an accepted attribution loads
/// onto a memory-profile pack unchanged, and each refusal names the vector's
/// dotted field. The vectors pin persona and flow packages, which ck-mc does
/// not install, so each attribution rides a memory-profile pack through the
/// same reader an install check runs. Vectors: prefrontal
/// `test-vectors/ck-catalog-v1/manifest.json` at
/// `cf6a0044233d066285a4a0212618ac24a79d9e67`, copied to
/// `crates/mc-module/testdata/ck-catalog-v1/manifest.json` (sha256
/// `3c266612...6d39`).
#[test]
fn amendment_14_forked_from_vectors_decode_like_the_catalog() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../mc-module/testdata/ck-catalog-v1/manifest.json"
    ))
    .unwrap();
    let cases = vectors["cases"].as_array().unwrap();
    let forked: Vec<&Value> = cases
        .iter()
        .filter(|case| {
            case["name"]
                .as_str()
                .is_some_and(|name| name.contains("forked_from"))
        })
        .collect();
    assert_eq!(
        forked.len(),
        14,
        "Amendment 14 pins fourteen forked_from cases"
    );
    for case in forked {
        let name = case["name"].as_str().unwrap();
        let manifest: Value =
            serde_json::from_str(case["manifest_text"].as_str().unwrap()).unwrap();
        let mut env = bundled::packages()[1].env.clone();
        env["forked_from"] = manifest.get("forked_from").cloned().unwrap_or(Value::Null);
        let decoded = Package::decode(
            &serde_json::to_vec(&env).unwrap(),
            bundled::packages()[1].files.clone(),
        );
        if case["expect"]["ok"] == true {
            decoded.unwrap_or_else(|error| {
                panic!("{name}: the catalog accepts it, refused here: {error:?}")
            });
        } else {
            let refusal = decoded
                .err()
                .unwrap_or_else(|| panic!("{name}: the catalog refuses it, decoded here"));
            assert_eq!(refusal.code, "profile_schema_invalid", "{name}");
            let field = case["expect"]["field"].as_str().unwrap();
            assert_eq!(refusal.detail, format!("invalid {field}"), "{name}");
        }
    }
}

#[test]
fn schema_integer_accepts_integral_json_number() {
    let mut body = bundled::packages()[1].env["body"].clone();
    body["categories"][0]["render_order"] = json!(1.0);
    schema::validate(&body).unwrap();
    body["categories"][0]["render_order"] = json!(1.5);
    assert_eq!(
        schema::validate(&body).unwrap_err().code,
        "profile_schema_invalid"
    );
}

#[test]
fn loading_a_profile_builds_no_regular_expression_twice() {
    let packages = bundled::packages();
    // The first load builds what no other test thread has built yet.
    load_chain(packages).unwrap();
    let before = regex_builds();
    load_chain(packages).unwrap();
    load_chain(packages).unwrap();
    assert_eq!(regex_builds(), before, "a pattern was built again");
}

#[test]
fn kept_schema_patterns_still_reject() {
    let mut body = bundled::packages()[1].env["body"].clone();
    body["categories"][0]["tag"] = json!("not a tag");
    for _ in 0..2 {
        let refusal = schema::validate(&body).unwrap_err();
        assert_eq!(refusal.code, "profile_schema_invalid");
        assert!(
            refusal.detail.contains("\"not a tag\" does not match"),
            "{}",
            refusal.detail
        );
    }
}

#[test]
fn the_bundled_schema_is_parsed_once_not_per_check() {
    let body = &bundled::packages()[1].env["body"];
    // The first check parses it unless another test thread already has.
    schema::validate(body).unwrap();
    let before = schema::schema_parses();
    schema::validate(body).unwrap();
    schema::validate(body).unwrap();
    assert_eq!(
        schema::schema_parses(),
        before,
        "the schema was parsed again"
    );
}

#[test]
fn bundled_packages_are_shared_not_copied() {
    let (first, second) = (bundled::packages(), bundled::packages());
    let member = |package: &Package| package.files.values().next().unwrap().as_ptr();
    for at in 0..2 {
        assert!(std::ptr::eq(
            first[at].ck_bytes.as_ptr(),
            second[at].ck_bytes.as_ptr()
        ));
        assert!(std::ptr::eq(member(&first[at]), member(&second[at])));
    }
}

fn entry<'a>(body: &'a mut Value, collection: &str, id: &str) -> &'a mut Value {
    body[collection]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|c| c["id"] == id)
        .unwrap()
}

/// Generates the 28 invalid variants in negative-to-code.json, in source order.
/// Only valid packages are copied; invalid manifests are generated in memory.
fn negative(index: usize, base: &mut Value, swe: &mut Value) {
    let b = &mut base["body"];
    let s = &mut swe["body"];
    match index {
        0 => s["load_mode"] = "always".into(),
        1 => entry(s,"categories","swe:naming")["id"] = "NAMING".into(),
        2 => entry(s,"categories","swe:naming")["id"] = "base:naming".into(),
        3 => { let mut c = entry(s,"categories","swe:naming").clone(); c["id"] = "base:identity".into(); c["tag"] = "IDENTITY".into(); s["categories"].as_array_mut().unwrap().push(c); }
        4 => entry(s,"categories","swe:naming")["tag"] = "COMMUNICATION".into(),
        5 => entry(s,"categories","swe:naming")["tag"] = "UNCATEGORISED".into(),
        6 => { for i in 0..13 { let mut c = entry(s,"categories","swe:naming").clone(); let id = format!("swe:extra-{i}"); c["id"] = id.clone().into(); c["tag"] = format!("EXTRA_{i}").into(); s["categories"].as_array_mut().unwrap().push(c); s["retention"]["category_ttl_ms"][id] = Value::Null; } }
        7 => { let c = entry(s,"categories","swe:dev-environment"); c["sensitive"] = true.into(); c["visibility"] = "all-profiles".into(); }
        8 => entry(s,"categories","swe:naming")["decay_class"] = "forever".into(),
        9 => entry(s,"categories","swe:naming")["default_level"] = "global".into(),
        10 => s["extraction"]["events"][0]["consumer"] = "swe:missing".into(),
        11 => entry(s,"tasks","swe:reflect-patterns")["enabled"] = false.into(),
        12 => s["extraction"]["events"][0]["consumer"] = "swe:curate".into(),
        13 => s["extraction"]["events"][0]["fields"]["optional"].as_array_mut().unwrap().push("blast_radius".into()),
        14 => entry(s,"tasks","swe:curate")["actions"].as_array_mut().unwrap().push("set-scope".into()),
        15 => entry(s,"tasks","swe:curate")["reads"].as_array_mut().unwrap().push("git".into()),
        16 => { entry(s,"tasks","swe:reflect-patterns")["prompts"].as_object_mut().unwrap().remove("system"); }
        17 => s["prompts"]["dreamer/swe:curate/system"]["sections"] = json!([{"id":"body","file":"prompts/dreamer/curate/user.md"}]),
        18 => entry(s,"tasks","swe:curate")["settings"] = json!({"min_proof_count":2}),
        19 => {
            let mut task = b["tasks"][0].clone(); task["id"] = "base:extra-review".into(); task["enabled"] = true.into(); b["tasks"].as_array_mut().unwrap().push(task);
            let mut task = s["tasks"][0].clone();
            for (k,v) in json!({"id":"base:extra-review","kind":"review-user-memories","reads":["historian-user-observations"],"evidence":[],"actions":["promote"],"categories":[],"prompts":{"system":"dreamer/base:review-user-memories/system","user":"dreamer/base:review-user-memories/user"},"enabled":false,"override":true}).as_object().unwrap() { task[k] = v.clone(); }
            s["tasks"].as_array_mut().unwrap().push(task);
        }
        20 => s["prompts"]["dreamer/base:review-user-memories/user"]["sections"].as_array_mut().unwrap().push(json!({"id":"intro","override":true,"file":"prompts/dreamer/review-user-memories/user.swe-categories.md"})),
        21 => { s["extend"].as_array_mut().unwrap().pop(); }
        22 => s["prompts"]["historian/system"]["sections"].as_array_mut().unwrap().push(json!({"id":"output","override":true,"file":"prompts/historian/system/persona.md"})),
        23 => s["prompts"]["main-agent/ctx_memory.description.full"] = json!({"sections":[{"id":"body","file":"prompts/historian/system/persona.md"}]}),
        24 => { s["serves"].as_array_mut().unwrap().push("@acme/domain-software".into()); s["default_for"].as_array_mut().unwrap().push("@acme/domain-software".into()); }
        25 => { s["abstract"] = true.into(); s["serves"] = json!([]); s["default_for"] = json!([]); }
        26 => swe["requires"]["packages"] = json!({}),
        27 => swe["requires"]["packages"]["@cortexkit/memory-base"] = "^2.0.0".into(),
        _ => panic!("unexpected NEGATIVE row"),
    }
}

#[test]
fn all_28_generated_negative_variants_refuse_with_authored_detail() {
    let table: Vec<Value> = serde_json::from_str(include_str!(
        "../../../mc-module/testdata/memory_profile/negative-to-code.json"
    ))
    .unwrap();
    assert_eq!(table.len(), 28);
    for (i, row) in table.iter().enumerate() {
        let mut packages = bundled::packages().to_vec();
        let (base, swe) = packages.split_at_mut(1);
        negative(i, &mut base[0].env, &mut swe[0].env);
        let refusal = load_chain(&packages).unwrap_err();
        assert_eq!(
            refusal.code, row["code"],
            "{}: {}",
            row["name"], refusal.detail
        );
        assert!(
            refusal.detail.contains(text(row, "expect")),
            "{}: expected {:?}, got {:?}",
            row["name"],
            row["expect"],
            refusal.detail
        );
    }
}

#[test]
fn third_party_profile_cannot_claim_foreign_default() {
    let mut packages = vec![bundled::packages()[0].clone(), legal_package()];
    for field in ["serves", "default_for"] {
        packages[1].env["body"][field]
            .as_array_mut()
            .unwrap()
            .push("@cortexkit/domain-software".into());
    }
    assert_eq!(
        load_chain(&packages).unwrap_err().code,
        "default_scope_mismatch"
    );
    packages[1].env["body"]["unknown"] = true.into();
    assert_eq!(
        load_chain(&packages).unwrap_err().code,
        "profile_schema_invalid"
    );
}

fn project(domain: Option<&str>) -> ContextAnswer<ProjectContext> {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../../mc-module/testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
    ))
    .unwrap();
    let mut value = records[0]["reply"]["result"].clone();
    value["domain"] = json!(domain);
    ContextAnswer::Answer(serde_json::from_value(value).unwrap())
}

fn session(pins: Vec<Value>) -> ContextAnswer<SessionContext> {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../../mc-module/testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-session-populated.json"
    ))
    .unwrap();
    let mut value = records[0]["reply"]["result"].clone();
    value["pins"] = pins.into();
    ContextAnswer::Answer(serde_json::from_value(value).unwrap())
}

fn swe_pin() -> Value {
    json!({"kind":"memory-profile","name":"@cortexkit/memory-swe","version":"1.3.2","manifest_sha256":SWE_MANIFEST_SHA256,"archive_sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","publisher_fingerprint":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","status":null})
}

fn outcome(domain: Option<&str>, pins: Vec<Value>, installed: &[Profile]) -> MemoryContext {
    resolve(&project(domain), &session(pins), installed)
}
fn resolved(context: &MemoryContext, source: &str) {
    assert_eq!(context.profile.state, "resolved");
    assert_eq!(
        context.profile.name.as_deref(),
        Some("@cortexkit/memory-swe")
    );
    assert_eq!(context.profile.resolution.as_deref(), Some(source));
}

#[test]
fn null_domain_uses_parity_bundled_default() {
    resolved(&outcome(None, vec![], &[]), "bundled_default");
}
#[test]
fn software_domain_uses_domain_default() {
    resolved(
        &outcome(Some("@cortexkit/domain-software"), vec![], &[]),
        "domain_default",
    );
}
#[test]
fn unknown_domain_is_unresolved() {
    assert_eq!(
        outcome(Some("@acme/domain-legal"), vec![], &[])
            .profile
            .state,
        "unresolved"
    );
}
#[test]
fn two_owning_scope_claimants_conflict() {
    let a = legal();
    let mut b = a.clone();
    b.name = "@acme/memory-other".into();
    assert_eq!(
        outcome(Some("@acme/domain-legal"), vec![], &[a, b])
            .profile
            .state,
        "conflict"
    );
}
#[test]
fn two_distinct_memory_profile_pins_conflict() {
    let a = swe_pin();
    let mut b = a.clone();
    b["version"] = "2.0.0".into();
    assert_eq!(outcome(None, vec![a, b], &[]).profile.state, "conflict");
}
#[test]
fn duplicate_memory_profile_pin_is_not_a_conflict() {
    resolved(&outcome(None, vec![swe_pin(), swe_pin()], &[]), "agent_pin");
}
#[test]
fn matching_raw_ck_manifest_pin_resolves() {
    let mut pin = swe_pin();
    pin["role"] = json!("project");
    let context = outcome(Some("@cortexkit/domain-software"), vec![pin.clone()], &[]);
    resolved(&context, "agent_pin");
    assert_eq!(context.profile.version.as_deref(), Some("1.3.2"));
    assert_eq!(context.profile.pin, Some(pin));
}
#[test]
fn bundled_pin_version_mismatch_is_unavailable() {
    let mut pin = swe_pin();
    pin["version"] = "9.0.0".into();
    assert_eq!(outcome(None, vec![pin], &[]).profile.state, "unavailable");
}

#[test]
fn stored_swe_1_1_pin_stays_usable_but_a_fresh_old_pin_does_not_match() {
    let mut pin = swe_pin();
    pin["version"] = json!("1.1.0");
    pin["manifest_sha256"] =
        json!("7740dce92ba65bd02ea5d30a54e6f88fca0ea5709d1ca9d5424470a59fe367ed");
    let domain = Some("@cortexkit/domain-software");
    assert_eq!(
        outcome(domain, vec![pin.clone()], &[]).profile.state,
        "unavailable"
    );

    let mut saved = outcome(domain, vec![], &[]);
    saved.profile.resolution = Some("agent_pin".into());
    saved.profile.version = Some("1.1.0".into());
    saved.profile.digest =
        Some("735f1eff0364c198d7f401090756e8facb1b4699fc2d0ddca05a0162920e5ac7".into());
    saved.profile.pin = Some(pin);
    let saved: MemoryContext =
        serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
    assert_eq!(prompt_profile(Some(&saved)).unwrap().version, "1.3.2");
    let pack = crate::memory_categories::pack_state(Some(&saved));
    assert_eq!(
        (pack.state, pack.version, pack.reason),
        ("chosen", Some("1.3.2"), None)
    );
    let authority = crate::memory_levels::Authority::from_context(&saved).unwrap();
    assert_eq!(authority.categories.refused(), None);
    assert_eq!(authority.profile.unwrap().version, "1.1.0");
}
#[test]
fn bundled_pin_hash_mismatch_is_unavailable() {
    let mut pin = swe_pin();
    pin["manifest_sha256"] = format!("0{}", &SWE_MANIFEST_SHA256[1..]).into();
    assert_eq!(outcome(None, vec![pin], &[]).profile.state, "unavailable");
}
#[test]
fn one_changed_ck_byte_refuses_pin_identity() {
    let mut bytes = bundled::packages()[1].ck_bytes.clone();
    bytes.push(b' ');
    let mut pin = swe_pin();
    pin["manifest_sha256"] = sha256(&bytes).into();
    assert_eq!(outcome(None, vec![pin], &[]).profile.state, "unavailable");
}

fn decode_body(package: &Package, edit: impl FnOnce(&mut Value)) -> Result<Package> {
    let mut env = package.env.clone();
    edit(&mut env["body"]);
    Package::decode(&serde_json::to_vec(&env).unwrap(), package.files.clone())
}

fn without_default(body: &mut Value) {
    body.as_object_mut().unwrap().remove("default_for");
}

#[test]
fn both_bundled_packages_load_at_their_declared_roles() {
    let [base, swe] = bundled::packages() else {
        panic!("expected a base and project pack");
    };
    for (package, version, role) in [(base, "1.2.2", "base"), (swe, "1.3.2", "project")] {
        assert_eq!(package.env["version"], version);
        assert_eq!(package.env["body"]["role"], role);
    }
    assert!(base.env["body"].get("default_for").is_none());
    assert_eq!(bundled::swe().unwrap().role, Some(load::Role::Project));
}

#[test]
fn all_roleless_fixture_packs_validate() {
    let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../mc-module"))
        .join("testdata/memory_profile");
    for dir in std::fs::read_dir(root).unwrap() {
        let dir = dir.unwrap().path();
        if dir.is_dir() {
            for name in ["ck.json", "manifest.json"] {
                let path = dir.join(name);
                if path.is_file() {
                    let env: Value =
                        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                    assert!(env["body"].get("role").is_none(), "{path:?}");
                    schema::validate(&env["body"]).unwrap();
                }
            }
        }
    }
}

#[test]
fn roleless_pack_still_requires_default_for() {
    let err = decode_body(&legal_package(), without_default).unwrap_err();
    assert_eq!(err.detail, "body: missing required field \"default_for\"");
}

#[test]
fn roleless_property_fault_precedes_the_conditional_default_requirement() {
    // Whether default_for is required depends on role, so the schema checks
    // it in allOf, after the property checks. A body with both faults is
    // still refused, but its first detail names the property fault.
    for (field, invalid, detail) in [
        ("zzz", json!(1), "body: unknown field zzz"),
        ("serves", json!("x"), "body.serves: expected \"array\""),
        (
            "schema",
            json!("wrong"),
            "body.schema: must be \"mc/memory-profile@1\"",
        ),
        (
            "tag",
            json!("not a tag"),
            "body.categories[0].tag: \"not a tag\" does not match ^[A-Z][A-Z0-9_]{1,31}$",
        ),
    ] {
        let error = decode_body(&bundled::packages()[1], |body| {
            body.as_object_mut().unwrap().remove("role");
            without_default(body);
            if field == "tag" {
                body["categories"][0]["tag"] = invalid;
            } else {
                body[field] = invalid;
            }
        })
        .unwrap_err();
        assert_eq!(error.code, "profile_schema_invalid", "{field}");
        assert_eq!(error.detail, detail, "{field}");
    }
}

#[test]
fn project_pack_loads_with_and_without_a_default() {
    let [base, swe] = bundled::packages() else {
        panic!("expected two bundled packages")
    };
    for keep_default in [true, false] {
        let leaf = decode_body(swe, |body| {
            body["role"] = json!("project");
            if !keep_default {
                without_default(body);
            }
        })
        .unwrap();
        let profile = load_chain(&[base.clone(), leaf]).unwrap();
        assert_eq!(profile.role, Some(load::Role::Project));
        assert_eq!(profile.name, "@cortexkit/memory-swe");
        assert_eq!(profile.effective_category("NAMING"), Some("swe:naming"));
    }
}

#[test]
fn project_defaults_still_have_to_be_served_unique_and_owned() {
    let input = &bundled::packages()[1];
    for (default, serves, detail) in [
        (
            json!(["@cortexkit/domain-other"]),
            None,
            "default_for is not in serves",
        ),
        (
            json!(["@cortexkit/domain-software", "@cortexkit/domain-software"]),
            None,
            "body.default_for: items are not unique",
        ),
        (
            json!(["software"]),
            None,
            "body.default_for[0]: \"software\" does not match",
        ),
        (
            json!(["@example/domain-other"]),
            Some(json!(["@example/domain-other"])),
            "default_scope_mismatch: publisher does not own domain",
        ),
    ] {
        let error = decode_body(input, |body| {
            body["role"] = json!("project");
            body["default_for"] = default;
            if let Some(serves) = serves {
                body["serves"] = serves;
            }
        })
        .unwrap_err();
        assert!(error.detail.starts_with(detail), "{error:?}");
    }
}

#[test]
fn base_and_agent_packs_require_default_for_to_be_absent() {
    for role in ["agent", "base"] {
        // A non-abstract pack already serving the domain proves refusal comes
        // from its role, not the abstract-pack or serves rules.
        let input = &bundled::packages()[1];
        for value in [json!([]), json!(["@cortexkit/domain-software"])] {
            let error = decode_body(input, |body| {
                body["role"] = json!(role);
                body["default_for"] = value;
            })
            .unwrap_err();
            assert_eq!(
                error.detail,
                format!("body.default_for: not allowed for role {role}")
            );
        }
        let leaf = decode_body(input, |body| {
            body["role"] = json!(role);
            without_default(body);
        })
        .unwrap();
        let profile = load_chain(&[bundled::packages()[0].clone(), leaf]).unwrap();
        assert!(profile.body.get("default_for").is_none());
    }
}

#[test]
fn unknown_and_non_string_roles_are_refused_at_the_member() {
    for (role, detail) in [
        (json!("persona"), "body.role: not in enum"),
        (json!(7), "body.role: expected \"string\""),
        (Value::Null, "body.role: expected \"string\""),
    ] {
        let err = decode_body(&bundled::packages()[1], |body| body["role"] = role).unwrap_err();
        assert_eq!(err.code, "profile_schema_invalid");
        assert_eq!(err.detail, detail);
    }
}

fn legal_role(role: &str) -> (Profile, Value) {
    let package = decode_body(&legal_package(), |body| {
        body["role"] = json!(role);
        if role != "project" {
            without_default(body);
        }
    })
    .unwrap();
    let mut pin = swe_pin();
    for key in ["name", "version"] {
        pin[key] = package.env[key].clone();
    }
    pin["manifest_sha256"] = json!(sha256(&package.ck_bytes));
    (
        load_chain(&[bundled::packages()[0].clone(), package]).unwrap(),
        pin,
    )
}

#[test]
fn agent_pin_leaves_project_resolution_unchanged_but_keeps_raw_pin() {
    let (agent, pin) = legal_role("agent");
    for domain in [
        None,
        Some("@cortexkit/domain-software"),
        Some("@example/no-default"),
    ] {
        let expected = outcome(domain, vec![], &[]);
        let mut actual = outcome(domain, vec![pin.clone()], std::slice::from_ref(&agent));
        assert_eq!(actual.profile.pin.take(), Some(pin.clone()));
        assert_eq!(actual, expected);
    }
}

#[test]
fn base_pin_is_unavailable_like_a_bundled_abstract_pin() {
    let (base, pin) = legal_role("base");
    let mut abstract_pin = swe_pin();
    let bundled_base = &bundled::packages()[0];
    for key in ["name", "version"] {
        abstract_pin[key] = bundled_base.env[key].clone();
    }
    abstract_pin["manifest_sha256"] = json!(sha256(&bundled_base.ck_bytes));
    for (pin, packs) in [(pin, vec![base]), (abstract_pin, vec![])] {
        let context = outcome(None, vec![pin.clone()], &packs);
        assert_eq!(context.profile.state, "unavailable");
        assert_eq!(context.profile.name, None);
        assert_eq!(context.profile.pin, Some(pin));
    }
}

#[test]
fn project_pin_preserves_legacy_full_pack_selection() {
    let (project_pack, pin) = legal_role("project");
    let actual = outcome(None, vec![pin.clone()], std::slice::from_ref(&project_pack));
    let legacy = legal();
    let mut legacy_pin = pin;
    legacy_pin["manifest_sha256"] = json!(sha256(&legacy.packages.last().unwrap().ck_bytes));
    let mut expected = outcome(None, vec![legacy_pin], &[legacy]);
    // A new manifest has new digests, but the choice, category ids, and all
    // other serialized context fields are unchanged.
    expected.profile.pin = actual.profile.pin.clone();
    expected.profile.digest = Some(project_pack.digest);
    assert_eq!(
        serde_json::to_vec(&actual).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
}

#[test]
fn stored_non_project_choices_are_unavailable_and_name_the_role() {
    for role in ["agent", "base"] {
        let (pack, _) = legal_role(role);
        install(pack.clone());
        let mut context = outcome(None, vec![], &[]);
        context.profile.name = Some(pack.name.clone());
        context.profile.version = Some(pack.version.clone());
        context.profile.digest = Some(pack.digest.clone());
        context.category_ids = Some(
            list(&pack.body, "categories")
                .iter()
                .map(|c| (text(c, "tag").to_owned(), text(c, "id").to_owned()))
                .collect(),
        );
        let state = crate::memory_categories::pack_state(Some(&context));
        assert_eq!(state.state, "unavailable");
        assert_eq!(state.name, Some(pack.name.as_str()));
        assert!(state.reason.unwrap().contains(role));
        let authority = crate::memory_levels::Authority::from_context(&context).unwrap();
        assert_eq!(authority.categories.refused(), state.reason);
        assert_eq!(
            prompt_profile(Some(&context)).unwrap().digest,
            bundled::swe().unwrap().digest
        );
    }
}

#[test]
fn non_project_packs_are_not_domain_defaults() {
    for role in ["agent", "base"] {
        let (mut pack, _) = legal_role(role);
        assert_eq!(
            outcome(Some("@acme/domain-legal"), vec![], &[pack.clone()])
                .profile
                .state,
            "unresolved"
        );
        // The resolver also receives loaded profiles directly. A stale or
        // synthesized candidate must not claim the domain with this role.
        pack.body["default_for"] = json!(["@acme/domain-legal"]);
        assert_eq!(
            outcome(Some("@acme/domain-legal"), vec![], &[pack])
                .profile
                .state,
            "unresolved"
        );
    }
}

fn same_profile(kept: &Profile, loaded: &Profile) {
    assert_eq!(
        (&kept.name, &kept.version, &kept.digest),
        (&loaded.name, &loaded.version, &loaded.digest)
    );
    assert_eq!(kept.body, loaded.body);
    assert_eq!(kept.packages.len(), loaded.packages.len());
    for (kept, loaded) in kept.packages.iter().zip(&loaded.packages) {
        assert_eq!(kept.ck_bytes, loaded.ck_bytes);
        assert_eq!(kept.files, loaded.files);
    }
}

#[test]
fn a_pinned_profile_is_loaded_once_not_per_call() {
    let context = outcome(None, vec![swe_pin()], &[]);
    resolved(&context, "agent_pin");
    same_profile(
        &prompt_profile(Some(&context)).unwrap(),
        &load_chain(bundled::packages()).unwrap(),
    );
    let before = load::chain_loads();
    for _ in 0..2 {
        assert_eq!(outcome(None, vec![swe_pin()], &[]), context);
        let profile = prompt_profile(Some(&context)).unwrap();
        assert_eq!(Some(&profile.digest), context.profile.digest.as_ref());
        assert_eq!(prompt_profile(None).unwrap().digest, profile.digest);
    }
    assert_eq!(load::chain_loads(), before, "a chain was loaded again");
}

/// A profile installed on this computer is one the choice by domain may
/// pick, and a session whose context chose it renders from it again, found
/// by the name, version and digest its context recorded. A context that
/// recorded another digest renders from the bundled coding profile.
#[test]
fn an_installed_profile_is_chosen_and_found_again_by_its_digest() {
    let legal = legal();
    install(legal.clone());
    let context = resolve(
        &project(Some("@acme/domain-legal")),
        &session(vec![]),
        &installed(),
    );
    assert_eq!(context.profile.state, "resolved");
    assert_eq!(
        context.profile.resolution.as_deref(),
        Some("domain_default")
    );
    assert_eq!(context.profile.digest.as_ref(), Some(&legal.digest));
    assert_eq!(prompt_profile(Some(&context)).unwrap().digest, legal.digest);

    let mut other = context.clone();
    other.profile.digest = Some("0".repeat(64));
    assert_eq!(
        prompt_profile(Some(&other)).unwrap().digest,
        bundled::swe().unwrap().digest
    );
}

/// A session keeps the memory context it got at its start. One stored
/// before the bundled profiles changed names a version and digest no
/// bundled profile has any more: its prompts and categories come from the
/// bundled coding profile, while its writes still name the profile it
/// chose and file older names where the store upgrade froze them.
#[test]
fn a_stored_context_whose_profile_changed_falls_back_to_the_bundled_profile() {
    use crate::memory_categories::Categories;
    use crate::memory_levels::{category_id, Authority};

    let mut stored = outcome(None, vec![], &[]);
    resolved(&stored, "bundled_default");
    stored.profile.version = Some("1.0.0".into());
    stored.profile.digest =
        Some("f4021571c87f852075fb17b9dd4f8df5414099481469b1475bc1ca5be80bf4a7".into());
    // A context of that time also mapped the older names.
    stored
        .category_ids
        .as_mut()
        .unwrap()
        .insert("KNOWN_ISSUES".into(), "swe:constraints".into());
    let stored: MemoryContext =
        serde_json::from_value(serde_json::to_value(&stored).unwrap()).unwrap();
    let bundled = bundled::swe().unwrap();

    assert_eq!(
        prompt_profile(Some(&stored)).unwrap().digest,
        bundled.digest
    );
    let categories = Categories::of_context(&stored);
    assert_eq!(&categories, Categories::bundled());
    assert_eq!(categories.refused(), None);
    let authority = Authority::from_context(&stored).unwrap();
    assert_eq!(
        authority
            .profile
            .as_ref()
            .map(|profile| profile.version.as_str()),
        Some("1.0.0")
    );
    assert_eq!(
        category_id("KNOWN_ISSUES", Some(&authority)),
        "swe:constraints"
    );

    // The same version with another digest falls back the same way.
    let mut other = stored.clone();
    other.profile.version = Some(bundled.version.clone());
    other.profile.digest = Some("0".repeat(64));
    assert_eq!(prompt_profile(Some(&other)).unwrap().digest, bundled.digest);
    assert_eq!(&Categories::of_context(&other), Categories::bundled());
}

#[test]
fn a_kept_profile_is_never_served_for_changed_package_bytes() {
    let bundled = bundled::packages();
    let kept = bundled::kept_chain(bundled).unwrap();
    // Same name, version and body as the bundled coding package, one byte
    // longer: a different package to anything that pins it.
    let mut ck = bundled[1].ck_bytes.clone();
    ck.push(b' ');
    let changed = [
        bundled[0].clone(),
        Package::decode(&ck, bundled[1].files.clone()).unwrap(),
    ];
    let reloaded = bundled::kept_chain(&changed).unwrap();
    assert_ne!(reloaded.digest, kept.digest);
    same_profile(&reloaded, &load_chain(&changed).unwrap());
    same_profile(&bundled::kept_chain(bundled).unwrap(), &kept);
}
#[test]
fn archive_hash_is_recorded_not_compared() {
    let mut pin = swe_pin();
    pin["archive_sha256"] =
        "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".into();
    resolved(&outcome(None, vec![pin], &[]), "agent_pin");
}
#[test]
fn persona_without_memory_profile_pin_skips_persona_step() {
    let mut pin = swe_pin();
    pin["kind"] = "persona".into();
    pin["name"] = "@acme/persona-lawyer".into();
    resolved(
        &outcome(Some("@cortexkit/domain-software"), vec![pin], &[]),
        "domain_default",
    );
}
fn blocked_pin() -> Value {
    let mut pin = swe_pin();
    pin["status"] = json!({"state":"revoked","blocked":true});
    pin
}
#[test]
fn blocked_pin_never_loads_for_unknown_domain() {
    let context = outcome(Some("@acme/domain-legal"), vec![blocked_pin()], &[]);
    assert_eq!(context.profile.state, "blocked");
    assert!(context.profile.digest.is_none());
}
#[test]
fn blocked_pin_falls_back_for_null_domain() {
    resolved(&outcome(None, vec![blocked_pin()], &[]), "bundled_default");
}
#[test]
fn blocked_pin_falls_back_for_software_domain() {
    resolved(
        &outcome(Some("@cortexkit/domain-software"), vec![blocked_pin()], &[]),
        "domain_default",
    );
}
#[test]
fn revoked_but_unblocked_pin_is_usable() {
    let mut pin = blocked_pin();
    pin["status"]["blocked"] = false.into();
    resolved(&outcome(None, vec![pin], &[]), "agent_pin");
}
#[test]
fn not_answering_has_null_snapshot_and_legacy_parity() {
    let context = resolve(
        &ContextAnswer::NotAnswering,
        &ContextAnswer::NotAnswering,
        &[],
    );
    assert_eq!(context.profile.state, "entorhinal_not_answering");
    assert_eq!(
        context.profile.resolution.as_deref(),
        Some("bundled_default")
    );
    assert!(context.snapshot_digest.is_none());
}

#[test]
fn session_category_snapshot_has_fixed_size_and_frozen_lookup() {
    let pin = outcome(None, vec![], &[]);
    let ids = pin.category_ids.as_ref().unwrap();
    // The profile's own categories only: the older names stay with the
    // store upgrade's frozen map.
    assert_eq!(ids.len(), 12);
    assert_eq!(
        serde_json::to_vec(ids).unwrap().len(),
        416,
        "per-session snapshot byte budget"
    );
    assert_eq!(ids.get("NAMING").map(String::as_str), Some("swe:naming"));
    assert_eq!(ids.get("KNOWN_ISSUES"), None);
    let decoded: MemoryContext =
        serde_json::from_value(serde_json::to_value(&pin).unwrap()).unwrap();
    assert_eq!(decoded.category_ids, pin.category_ids);
}
/// A pack version's major, minor and patch each stay within the catalog's
/// safe-integer bound: the bound-most version loads, anything past it is
/// refused as `profile_schema_invalid`, and numeric prerelease identifiers
/// stay unbounded.
#[test]
fn envelope_versions_stay_within_the_safe_integer() {
    let files = bundled::packages()[1].files.clone();
    let mut env = bundled::packages()[1].env.clone();
    env["version"] = "9007199254740991.0.0".into();
    let package = Package::decode(&serde_json::to_vec(&env).unwrap(), files.clone())
        .unwrap_or_else(|error| panic!("bound-most version: {error:?}"));
    let profile = load_chain(&[bundled::packages()[0].clone(), package]).unwrap();
    assert_eq!(profile.version, "9007199254740991.0.0");
    for version in [
        "9007199254740992.0.0",
        "0.9007199254740992.0",
        "0.0.9007199254740992",
    ] {
        let mut env = bundled::packages()[1].env.clone();
        env["version"] = version.into();
        let refusal =
            Package::decode(&serde_json::to_vec(&env).unwrap(), files.clone()).unwrap_err();
        assert_eq!(refusal.code, "profile_schema_invalid", "{version}");
    }
    // Numeric prerelease identifiers stay unbounded.
    let mut env = bundled::packages()[1].env.clone();
    env["version"] = "1.0.0-9007199254740992".into();
    let package = Package::decode(&serde_json::to_vec(&env).unwrap(), files)
        .unwrap_or_else(|error| panic!("unbounded prerelease: {error:?}"));
    load_chain(&[bundled::packages()[0].clone(), package]).unwrap();
}

/// A `requires` range past the safe-integer bound is refused as
/// `profile_schema_invalid`; the bound-most range decodes.
#[test]
fn requires_ranges_stay_within_the_safe_integer() {
    let files = bundled::packages()[1].files.clone();
    let parent = env_parent();
    let mut env = bundled::packages()[1].env.clone();
    env["requires"]["packages"][parent.as_str()] = json!("^9007199254740992.0.0");
    let refusal = Package::decode(&serde_json::to_vec(&env).unwrap(), files.clone()).unwrap_err();
    assert_eq!(refusal.code, "profile_schema_invalid");
    assert_eq!(refusal.detail, "invalid requires version range");
    let mut env = bundled::packages()[1].env.clone();
    env["requires"]["packages"][parent.as_str()] = json!("^9007199254740991.0.0");
    Package::decode(&serde_json::to_vec(&env).unwrap(), files).unwrap();
}

fn env_parent() -> String {
    bundled::packages()[1].env["requires"]["packages"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone()
}
