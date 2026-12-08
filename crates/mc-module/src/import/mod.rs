//! The `mc-import/v1` contract for importing a Magic Context 0.49 store.

pub mod list;
pub mod old_store;
pub mod service;
pub mod snapshot;
pub(crate) mod tables;
pub mod wire;

pub const SERVICE_ID: &str = "mc-import/v1";
pub const IMPORT_SCAN: &str = "import.scan";
pub const IMPORT_CHECK: &str = "import.check";
pub const IMPORT_PROJECT: &str = "import.project";
pub const IMPORT_RUN: &str = "import.run";
pub const OPS: [&str; 4] = [IMPORT_SCAN, IMPORT_CHECK, IMPORT_PROJECT, IMPORT_RUN];

/// Listing harness and the old store's payload harnesses, in precedence order.
/// The tag floor is session-wide and does not use this filter.
pub const HARNESS_MAP: [(&str, &[&str]); 3] = [
    ("opencode2", &["opencode2", "opencode"]),
    ("pi", &["pi"]),
    ("oh-my-pi", &["omp"]),
];
