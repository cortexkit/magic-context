//! Memory profiles: the bundled profile packages, and the choice of one
//! profile for a session. A profile names the memory
//! categories, with an id for each, that a session's new memories are
//! recorded under, and which of its categories a session under another
//! profile can read regardless of the memory's level.

pub(crate) mod bundled;
pub(crate) mod consumer;
mod context_types;
pub(crate) mod fetch;
mod frames;
mod history;
pub(crate) mod load;
pub(crate) mod project;
mod render;
mod resolve;
mod schema;
mod snapshot;
#[cfg(test)]
pub(crate) use snapshot::digest as snapshot_digest;
mod stretch_prompts;
pub mod summary_prompts;
pub(crate) mod task_kinds;
pub(crate) mod task_prompts;
pub(crate) mod visibility;

#[cfg(test)]
pub(crate) use self::{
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
pub(crate) use context_types::{ContextAnswer, ProjectContext, SessionContext, WorkspaceHead};
pub(crate) use fetch::Loader;
pub(crate) use frames::FRAMES;
pub(crate) use history::history_settings;
#[cfg(test)]
pub(crate) use load::TASK_KINDS;
pub(crate) use load::{
    document_frames, documents_outside_tasks, frames_outside_tasks, input_frames, load_chain,
    output_contracts, run_frames, task_contract, task_fills, task_input, task_prompt_roles,
    Package, Profile,
};
pub(crate) use render::{render, render_with_decisions_end};
#[cfg(test)]
pub(crate) use resolve::resolve;
pub(crate) use resolve::{
    bundled_identity, chosen_pack_missing, prompt_profile, resolve_project_default,
    stored_project_role_refusal, ProjectDefault,
};
pub use resolve::{MemoryContext, ProfilePin};
pub(crate) use schema::is_category_tag;
pub(crate) use stretch_prompts::{stretch_prompts, STRETCH_PROMPT_EPOCH};
#[cfg(feature = "managed-settings")]
pub(crate) use task_kinds::recorded as recorded_task_kinds;
pub(crate) use task_kinds::RECORD_KEY as TASK_KINDS_RECORD_KEY;
pub use task_kinds::{bundled_task_kinds, installed_task_kinds};

/// The bundled software profile: the only one ck-mc installs.
#[allow(dead_code)] // For the history head's workspace-level memories, not built yet.
pub(crate) fn bundled_swe() -> Result<Profile> {
    bundled::swe()
}

/// The published SWE chain before the keeper replaced mapping and verification.
/// Tests of those tasks use its original declarations and checksummed prompts.
/// A file a later SWE release changed is read from its published 1.2.1 copy
/// in the test data; every other file is still the bundled folder's.
#[cfg(test)]
pub(crate) fn legacy_swe_packages() -> &'static [Package] {
    static PACKAGES: std::sync::OnceLock<[Package; 2]> = std::sync::OnceLock::new();
    PACKAGES.get_or_init(|| {
        let ck = include_bytes!("../../testdata/memory_profile/memory-swe-1.2.1.ck.json");
        let env: Value = serde_json::from_slice(ck).unwrap();
        let crate_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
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

#[cfg(test)]
pub(crate) fn legacy_swe() -> Profile {
    bundled::kept_chain(legacy_swe_packages()).unwrap()
}

/// Stand-ins for additional compiled profiles in tests. Production has no
/// additional compiled profiles; the catalog cache is never a source of
/// defaults. A test installs its own with [`install`], for the test process.
pub(crate) fn installed() -> Vec<Profile> {
    #[cfg(test)]
    {
        registry::profiles()
    }
    #[cfg(not(test))]
    {
        Vec::new()
    }
}

#[cfg(test)]
pub(crate) use registry::install;

/// The profiles tests install, kept for the whole test process. Installing
/// only adds, and a profile is kept under its digest, so a test that
/// installs a profile never replaces another test's. Tests find their
/// profile by name, version and digest, so the others don't disturb them.
#[cfg(test)]
mod registry {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, PoisonError};

    use super::Profile;

    static INSTALLED: Mutex<BTreeMap<String, Profile>> = Mutex::new(BTreeMap::new());

    /// Install `profile` for every later choice in this process.
    pub(crate) fn install(profile: Profile) {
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
pub(crate) struct Refusal {
    pub code: String,
    pub detail: String,
}
type Result<T> = std::result::Result<T, Refusal>;
pub(crate) fn refuse(code: &str, detail: impl Into<String>) -> Refusal {
    Refusal {
        code: code.into(),
        detail: detail.into(),
    }
}
pub(crate) fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub(crate) fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map(Vec::as_slice).unwrap_or_default()
}
pub(crate) fn text<'a>(value: &'a Value, key: &str) -> &'a str {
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

#[cfg(test)]
pub(crate) mod desk_tests;
#[cfg(test)]
#[path = "pack_fixtures_tests.rs"]
pub(crate) mod pack_fixtures;
#[cfg(test)]
mod render_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod visibility_tests;
