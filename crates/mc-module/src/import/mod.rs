//! The `mc-import/v1` contract for importing a Magic Context 0.49 store.

pub mod chat_copy;
pub mod check;
pub mod harness_map;
pub mod list;
pub mod old_store;
mod opencode1;
pub(crate) mod origins;
pub mod positions;
pub mod project;
mod project_tables;
mod records;
pub mod run;
pub mod scan;
pub mod service;
pub mod snapshot;
pub(crate) mod tables;
pub mod tags;
pub mod view;
pub mod wire;

pub const SERVICE_ID: &str = "mc-import/v1";
pub const IMPORT_SCAN: &str = "import.scan";
pub const IMPORT_CHECK: &str = "import.check";
pub const IMPORT_PROJECT: &str = "import.project";
pub const IMPORT_RUN: &str = "import.run";
pub const OPS: [&str; 4] = [IMPORT_SCAN, IMPORT_CHECK, IMPORT_PROJECT, IMPORT_RUN];

pub use harness_map::HARNESS_MAP;
