//! Memory profiles: the bundled profile packages, and the choice of one
//! profile for a session. A profile names the memory
//! categories, with an id for each, that a session's new memories are
//! recorded under, and which of its categories a session under another
//! profile can read regardless of the memory's level.

pub mod bundled;
pub mod consumer;
mod context_types;
pub mod fetch;
mod frames;
mod history;
pub mod load;
pub mod project;
mod render;
mod resolve;
mod schema;
mod snapshot;
#[cfg(any(test, feature = "test-support"))]
pub use snapshot::digest as snapshot_digest;
mod stretch_prompts;
pub mod summary_prompts;
pub mod task_kinds;
pub mod task_prompts;
pub mod visibility;

#[cfg(any(test, feature = "test-support"))]
pub use self::{
    bundled::embedded_packages,
    history::BUNDLED,
    render::DEFAULT_DECISION_CHECKS,
    schema::SCHEMA_JSON,
    stretch_prompts::{FIRST, SHORTEN, SYSTEM},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub use bundled::{bundled_pack_inventory, BundledPack};
pub use context_types::{ContextAnswer, ProjectContext, SessionContext, WorkspaceHead};
pub use fetch::Loader;
pub use frames::FRAMES;
pub use history::history_settings;
#[cfg(any(test, feature = "test-support"))]
pub use load::TASK_KINDS;
pub use load::{
    document_frames, documents_outside_tasks, frames_outside_tasks, input_frames, load_chain,
    output_contracts, run_frames, task_contract, task_fills, task_input, task_prompt_roles,
    Package, Profile,
};
pub use render::{render, render_with_decisions_end};
#[cfg(any(test, feature = "test-support"))]
pub use resolve::resolve;
pub use resolve::{
    bundled_identity, chosen_pack_missing, prompt_profile, resolve_project_default,
    stored_project_role_refusal, ProjectDefault,
};
pub use resolve::{MemoryContext, ProfilePin};
pub use schema::is_category_tag;
pub use stretch_prompts::{stretch_prompts, STRETCH_PROMPT_EPOCH};
#[cfg(feature = "managed-settings")]
pub use task_kinds::recorded as recorded_task_kinds;
pub use task_kinds::RECORD_KEY as TASK_KINDS_RECORD_KEY;
pub use task_kinds::{bundled_task_kinds, installed_task_kinds};

/// The bundled software profile: the only one ck-mc installs.
#[allow(dead_code)] // For the history head's workspace-level memories, not built yet.
pub fn bundled_swe() -> Result<Profile> {
    bundled::swe()
}

/// The published SWE chain before the keeper replaced mapping and verification.
/// Tests of those tasks use its original declarations and checksummed prompts.
/// A file a later SWE release changed is read from its published 1.2.1 copy
/// in the test data; every other file is still the bundled folder's.
#[cfg(any(test, feature = "test-support"))]
pub fn legacy_swe_packages() -> &'static [Package] {
    static PACKAGES: std::sync::OnceLock<[Package; 2]> = std::sync::OnceLock::new();
    PACKAGES.get_or_init(|| {
        let ck =
            include_bytes!("../../../mc-module/testdata/memory_profile/memory-swe-1.2.1.ck.json");
        let env: Value = serde_json::from_slice(ck).unwrap();
        let crate_root = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../mc-module"));
        let root = crate_root.join("profiles/memory-swe");
        let published = crate_root.join("testdata/memory_profile/memory-swe-1.2.1");
        let files = list(&env, "files")
            .iter()
            .map(|file| {
                let path = text(file, "path");
                let kept = published.join(path);
                let source = if kept.is_file() {
                    kept
                } else {
                    root.join(path)
                };
                (path.into(), std::fs::read(source).unwrap())
            })
            .collect();
        [
            bundled::packages()[0].clone(),
            Package::decode(ck, files).unwrap(),
        ]
    })
}

#[cfg(any(test, feature = "test-support"))]
pub fn legacy_swe() -> Profile {
    bundled::kept_chain(legacy_swe_packages()).unwrap()
}

/// Stand-ins for additional compiled profiles in tests. Production has no
/// additional compiled profiles; the catalog cache is never a source of
/// defaults. A test installs its own with [`install`], for the test process.
pub fn installed() -> Vec<Profile> {
    #[cfg(any(test, feature = "test-support"))]
    {
        registry::profiles()
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        Vec::new()
    }
}

#[cfg(any(test, feature = "test-support"))]
pub use registry::install;

/// The profiles tests install, kept for the whole test process. Installing
/// only adds, and a profile is kept under its digest, so a test that
/// installs a profile never replaces another test's. Tests find their
/// profile by name, version and digest, so the others don't disturb them.
#[cfg(any(test, feature = "test-support"))]
mod registry {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, PoisonError};

    use super::Profile;

    static INSTALLED: Mutex<BTreeMap<String, Profile>> = Mutex::new(BTreeMap::new());

    /// Install `profile` for every later choice in this process.
    pub fn install(profile: Profile) {
        super::visibility::remember_checked(&profile.packages)
            .expect("distinct fixture namespaces");
        INSTALLED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(profile.digest.clone())
            .or_insert(profile);
    }

    pub(super) fn profiles() -> Vec<Profile> {
        INSTALLED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }
}

/// Why a profile package or chain was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub code: String,
    pub detail: String,
}
type Result<T> = std::result::Result<T, Refusal>;
pub fn refuse(code: &str, detail: impl Into<String>) -> Refusal {
    Refusal {
        code: code.into(),
        detail: detail.into(),
    }
}
pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map(Vec::as_slice).unwrap_or_default()
}
pub fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// Build a regular expression. Every pattern in this module is built once and
/// kept, in a static or in the schema check's cache: a profile chain is loaded
/// and checked again on each Setup, and building a pattern allocates far more
/// than matching with it. Tests count the builds here to hold that.
fn compile_regex(pattern: &str) -> std::result::Result<regex::Regex, regex::Error> {
    #[cfg(test)]
    REGEX_BUILDS.with(|builds| builds.set(builds.get() + 1));
    regex::Regex::new(pattern)
}

#[cfg(test)]
thread_local! {
    /// How many regular expressions this thread built through `compile_regex`.
    /// Per thread, so tests running in parallel don't count each other's.
    static REGEX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn regex_builds() -> usize {
    REGEX_BUILDS.with(std::cell::Cell::get)
}

#[cfg(any(test, feature = "test-support"))]
pub mod desk_tests;
#[cfg(any(test, feature = "test-support"))]
#[path = "pack_fixtures_tests.rs"]
pub mod pack_fixtures;
#[cfg(test)]
mod render_tests;
#[cfg(test)]
mod tests;
#[cfg(any(test, feature = "test-support"))]
pub mod visibility_tests;
