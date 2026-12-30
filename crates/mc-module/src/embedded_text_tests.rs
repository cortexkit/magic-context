use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use regex::Regex;

use crate::health::summaries;
use crate::{calibration, catalog, config, context_db, doctor, memory_profile, retire};

// Paths are relative to the crate. Take the bytes from the actual product
// constants, not a second inclusion that could hide a change to those constants.
fn visit_embedded_text(mut visit: impl FnMut(&str, &str, &[u8])) {
    macro_rules! entry {
        ($path:literal, $constant:path) => {
            visit($path, stringify!($constant), $constant.as_bytes());
        };
    }
    entry!(
        "../../packages/plugin/src/hooks/magic-context/tokenizer-calibration-seeds.json",
        calibration::SEEDS_JSON
    );
    entry!("assets/tool_catalog_v1.json", catalog::DEFINITION_JSON);
    entry!("assets/catalog_tools_only.txt", catalog::TOOLS_ONLY_FULL);
    entry!(
        "assets/catalog_tools_only_light.txt",
        catalog::TOOLS_ONLY_LIGHT
    );
    entry!("assets/settings-schema.json", config::SETTINGS_SCHEMA_JSON);
    entry!(
        "../../packages/plugin/src/features/magic-context/storage-db.ts",
        context_db::STORAGE_SOURCE
    );
    entry!(
        "../../packages/plugin/src/features/magic-context/migrations.ts",
        context_db::MIGRATION_SOURCE
    );
    entry!("testdata/context-schema.sql", context_db::FRESH_SCHEMA);
    entry!("doctor-manifest.json", doctor::MANIFEST);
    entry!(
        "testdata/retire-schema-inventory.txt",
        retire::decide::SCHEMA_INVENTORY
    );
    entry!(
        "testdata/retire-trigger-inventory.txt",
        retire::decide::TRIGGER_INVENTORY
    );
    entry!("src/health-summary/context-db.txt", summaries::CONTEXT_DB);
    entry!("src/health-summary/sessions-db.txt", summaries::SESSIONS_DB);
    entry!(
        "src/health-summary/join-history.txt",
        summaries::JOIN_HISTORY
    );
    entry!(
        "src/health-summary/replica-store.txt",
        summaries::REPLICA_STORE
    );
    entry!("src/health-summary/bus.txt", summaries::BUS);
    entry!("src/health-summary/epoch-hold.txt", summaries::EPOCH_HOLD);
    entry!("src/health-summary/hub-hold.txt", summaries::HUB_HOLD);
    entry!(
        "src/health-summary/hub-space-full.txt",
        summaries::HUB_SPACE_FULL
    );
    entry!(
        "src/health-summary/hub-space-near-limit.txt",
        summaries::HUB_SPACE_NEAR_LIMIT
    );
    entry!(
        "src/health-summary/hub-space-warning.txt",
        summaries::HUB_SPACE_WARNING
    );
    entry!(
        "src/health-summary/replica-failure.txt",
        summaries::REPLICA_FAILURE
    );
    entry!(
        "src/health-summary/default-settings.txt",
        summaries::DEFAULT_SETTINGS
    );
    entry!("src/health-summary/snapshot.txt", summaries::SNAPSHOT);
    entry!("src/memory_profile/history.json", memory_profile::BUNDLED);
    entry!(
        "src/memory_profile/decision-checks.default.md",
        memory_profile::DEFAULT_DECISION_CHECKS
    );
    entry!(
        "profiles/schema/mc-memory-profile-v1.schema.json",
        memory_profile::SCHEMA_JSON
    );
    entry!(
        "src/memory_profile/stretch-prompts/system.md",
        memory_profile::SYSTEM
    );
    entry!(
        "src/memory_profile/stretch-prompts/first-message.md",
        memory_profile::FIRST
    );
    entry!(
        "src/memory_profile/stretch-prompts/shorten.md",
        memory_profile::SHORTEN
    );

    for (name, text) in memory_profile::FRAMES {
        visit(&format!("frames/{name}.md"), "FRAMES", text.as_bytes());
    }
    memory_profile::embedded_packages(|profile, manifest, files| {
        visit(
            &format!("profiles/{profile}/ck.json"),
            "profile manifest",
            manifest,
        );
        for (name, bytes) in files {
            visit(
                &format!("profiles/{profile}/{name}"),
                "profile member",
                &bytes,
            );
        }
    });
}

#[test]
fn embedded_product_text_has_no_carriage_returns() {
    visit_embedded_text(|path, name, bytes| {
        assert!(
            !bytes.contains(&b'\r'),
            "{name} ({path}) contains a carriage return; pin it to LF in .gitattributes"
        );
    });
}

fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => assert!(result.pop(), "{}", path.display()),
            Component::CurDir => (),
            other => result.push(other),
        }
    }
    result
}

// Inline test items are annotated, and rustfmt aligns each closing delimiter
// with its item. Keep blank lines so diagnostics retain line numbers.
pub(crate) fn production_source(source: &str) -> String {
    let mut production = String::new();
    let mut test_item = None;
    let mut in_body = false;
    for line in source.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if let Some(start_indent) = test_item {
            if in_body {
                if indent == start_indent && (trimmed.starts_with('}') || trimmed.starts_with("];"))
                {
                    test_item = None;
                    in_body = false;
                }
            } else if !trimmed.starts_with('#') && !trimmed.starts_with("//") && !trimmed.is_empty()
            {
                if trimmed.ends_with(';') {
                    test_item = None;
                } else if trimmed.ends_with('{') || trimmed.ends_with('[') {
                    in_body = true;
                }
            }
        } else if trimmed == "#[cfg(test)]"
            || trimmed == "#[cfg(any(test, feature = \"test-support\"))]"
            || trimmed.starts_with("#[cfg(all(test,")
            || trimmed == "#[test]"
            || trimmed.starts_with("#[tokio::test")
        {
            test_item = Some(indent);
        } else if !trimmed.starts_with("//") {
            production.push_str(line);
        }
        production.push('\n');
    }
    production
}

/// A source file's text as tests that read source compare it: with LF line
/// ends, whatever the checkout wrote (Git for Windows checks text files out
/// with CRLF unless `.gitattributes` pins them).
pub(crate) fn source_text(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .replace("\r\n", "\n")
}

/// `path` below `root`, its components joined with `/` on every platform,
/// so a test can compare it with a name written in the source.
pub(crate) fn relative_name(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn rust_sources(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name = name.to_str().unwrap();
        let path = entry.path();
        if path.is_dir() {
            if !matches!(name, "tests" | "testdata") {
                rust_sources(&path, files);
            }
        } else if name.ends_with(".rs")
            && !name.ends_with("_tests.rs")
            && !matches!(
                name,
                "tests.rs" | "lease_double.rs" | "render_before_line.rs"
            )
        {
            // The last two names are test-only modules declared with cfg(test).
            files.push(path);
        }
    }
}

pub(crate) fn shipped_source_roots() -> [PathBuf; 8] {
    let module = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        module.join("src"),
        module.join("../mc-base/src"),
        module.join("../mc-db/src"),
        module.join("../mc-ports/src"),
        module.join("../mc-search/src"),
        module.join("../mc-view/src"),
        module.join("../mc-summary/src"),
        module.join("../mc-dreamer/src"),
    ]
}

/// Keep the paths of moved sources relative to their crate's `src`, as the
/// source guards' lists of known callers describe their role, not their crate.
pub(crate) fn shipped_rust_sources() -> Vec<(String, PathBuf)> {
    let mut sources = Vec::new();
    for root in shipped_source_roots() {
        let mut files = Vec::new();
        rust_sources(&root, &mut files);
        sources.extend(
            files
                .into_iter()
                .map(|file| (relative_name(&root, &file), file)),
        );
    }
    sources.sort();
    sources
}

#[test]
fn product_text_includes_are_in_the_registry() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut registered = BTreeSet::new();
    visit_embedded_text(|path, _, _| assert!(registered.insert(normalize(&root.join(path)))));

    let direct =
        Regex::new(r#"\binclude_(?:str|bytes)\s*!\s*[({\[]\s*(?:"([^"]+)"|r"([^"]+)"|())"#)
            .unwrap();
    let frame_include =
        Regex::new(r#"^concat!\(\s*"../../../mc-module/frames/",\s*\$name,\s*"\.md"\s*\)"#)
            .unwrap();
    let frame = Regex::new(r#"\bframe\s*!\s*\(\s*"([^"]+)"\s*\)"#).unwrap();
    let mut missing = Vec::new();
    for (name, file) in shipped_rust_sources() {
        let source = production_source(&fs::read_to_string(&file).unwrap());
        let is_frame_table = name == "memory_profile/frames.rs";
        let mut check = |path: PathBuf| {
            if !registered.remove(&path) {
                missing.push(format!("{} includes {}", file.display(), path.display()));
            }
        };
        for include in direct.captures_iter(&source) {
            if let Some(path) = include.get(1).or_else(|| include.get(2)) {
                check(normalize(&file.parent().unwrap().join(path.as_str())));
            } else {
                let at = include.get(0).unwrap().end();
                let line = source[..at].bytes().filter(|&b| b == b'\n').count() + 1;
                assert!(
                    is_frame_table && frame_include.is_match(&source[at..]),
                    "{}:{line}: unrecognized embedded path; register it with the line-ending test",
                    file.display()
                );
            }
        }
        if is_frame_table {
            for invocation in frame.captures_iter(&source) {
                check(root.join(format!("frames/{}.md", &invocation[1])));
            }
        }
    }
    assert!(missing.is_empty() && registered.is_empty(), "unregistered product includes: {missing:#?}\nregistry entries without a product include: {registered:#?}");
}
