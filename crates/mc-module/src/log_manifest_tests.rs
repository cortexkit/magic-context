use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use cortexkit_doctor::{LogSource, Manifest, ModuleId};
use cortexkit_log_manifest::{generate, Diagnostic, ManifestMetadata};

const CRATES: &[&str] = &[
    "mc-module",
    "mc-base",
    "mc-db",
    "mc-ports",
    "mc-search",
    "mc-view",
    "mc-summary",
    "mc-dreamer",
];

fn copy_sources(src: &Path, dst: &Path, crate_root: bool) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let source = entry.path();
        let dest = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_sources(&source, &dest, false);
        } else if source.extension().is_some_and(|ext| ext == "rs")
            && !(crate_root && entry.file_name() == "lib.rs")
        {
            assert!(!dest.exists(), "two crates declare {}", dest.display());
            fs::copy(source, dest).unwrap();
        }
    }
}

pub(crate) fn generate_module_manifest(metadata: &ManifestMetadata) -> (Manifest, Vec<Diagnostic>) {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let view = tempfile::tempdir().unwrap();
    let module = view.path().join("crates/mc-module");
    let src = module.join("src");
    // The test-support telemetry reader uses a path to the dashboard's
    // source. Keep that path valid in the generator's synthetic checkout.
    let reader = Path::new("packages/dashboard/src-tauri/src/historian_telemetry.rs");
    let reader_in_view = view.path().join(reader);
    fs::create_dir_all(reader_in_view.parent().unwrap()).unwrap();
    fs::copy(crates.parent().unwrap().join(reader), reader_in_view).unwrap();
    let mut lib = String::new();
    // The pinned generator scans one package. The manifest's targets name
    // stable IDs, not runtime tracing targets, so scan the real module trees
    // as one mc_module library, under their original relative source paths.
    for (index, package) in CRATES.iter().enumerate() {
        let original = crates.join(package).join("src");
        copy_sources(&original, &src, true);
        for line in fs::read_to_string(original.join("lib.rs")).unwrap().lines() {
            if index == 0 || !line.starts_with("//!") {
                lib.push_str(line);
                lib.push('\n');
            }
        }
    }
    fs::write(src.join("lib.rs"), lib).unwrap();
    fs::write(
        module.join("Cargo.toml"),
        "[package]\nname = \"mc-module\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"ck-mc\"\npath = \"src/main.rs\"\n",
    )
    .unwrap();
    generate(&module, metadata).unwrap_or_else(|error| panic!("could not scan ck-mc: {error}"))
}

fn template_texts(manifest: &Manifest) -> BTreeSet<String> {
    let json: serde_json::Value =
        serde_json::from_slice(&manifest.to_canonical_bytes().unwrap()).unwrap();
    json["templates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|template| template["text"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn every_production_log_has_a_manifest_template() {
    let metadata = ManifestMetadata::new(
        ModuleId::new("magic-context").unwrap(),
        "https://github.com/cortexkit/magic-context",
        vec![LogSource::new("logs/magic-context.*.log").unwrap()],
    );
    let (manifest, skipped) = generate_module_manifest(&metadata);
    assert!(!manifest.templates().is_empty());
    assert!(
        skipped.is_empty(),
        "{} ck-mc log calls could not be listed ({} distinct templates listed). \
         Use a fixed sentence as the final string literal, and log runtime values as named fields before it:\n{}",
        skipped.len(),
        manifest.templates().len(),
        skipped.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"),
    );
    let combined = template_texts(&manifest);
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let by_crate: Vec<_> = CRATES
        .iter()
        .map(|package| {
            let (original, _) = generate(crates.join(package), &metadata).unwrap();
            (package, template_texts(&original))
        })
        .collect();
    for (package, own) in &by_crate {
        assert!(
            own.iter().any(|text| by_crate
                .iter()
                .all(|(other, texts)| other == package || !texts.contains(text))),
            "{package} contributes no distinct templates"
        );
        assert!(
            own.is_subset(&combined),
            "{package} templates missing from the combined manifest: {:?}",
            own.difference(&combined)
        );
    }
}
