//! The `mc-import/v1` contract for importing a Magic Context 0.49 store.

pub(crate) mod backend;
pub mod chat_copy;
pub mod check;
pub mod copies;
pub mod harness_map;
pub mod list;
pub mod old_store;
mod opencode1;
pub(crate) mod origins;
pub mod positions;
pub mod project;
mod project_tables;
pub mod projects;
mod reconcile;
mod records;
pub(crate) mod session_note_origins;
pub(crate) use mc_db::import_holds::search_import_claims_destination;
pub(crate) use records::DELETED_CHAT_PREFIX;
pub mod run;
pub mod scan;
pub mod service;
pub mod snapshot;
pub mod tags;
#[cfg(feature = "context-db-timing")]
#[doc(hidden)]
pub mod timing;
pub mod view;
pub mod wire;

pub const SERVICE_ID: &str = "mc-import/v1";
pub const IMPORT_SCAN: &str = "import.scan";
pub const IMPORT_PROJECTS: &str = "import.projects";
pub const IMPORT_CHECK: &str = "import.check";
pub const IMPORT_PROJECT: &str = "import.project";
pub const IMPORT_RUN: &str = "import.run";
/// The capability claim saying `import.project` takes `old_projects`. A caller
/// sends the member only to a module with this claim, because one from before
/// refuses it as unknown.
pub(crate) const OLD_PROJECTS_PROVIDES: &str = "import-old-projects/v1";
pub const OPS: [&str; 5] = [
    IMPORT_SCAN,
    IMPORT_PROJECTS,
    IMPORT_CHECK,
    IMPORT_PROJECT,
    IMPORT_RUN,
];

pub use harness_map::HARNESS_MAP;

#[cfg(test)]
mod retire_tests;
