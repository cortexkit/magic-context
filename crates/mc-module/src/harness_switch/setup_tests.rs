//! A Setup request for the harness switch tests' chat workers. In a file of
//! its own because it names a preset, which the preset tables' source scan
//! allows only in files whose names end in `_tests.rs`.

pub(super) fn setup_request() -> cortexkit_role_compaction::setup::SetupRequest {
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    cortexkit_role_compaction::setup::SetupRequest::new(
        "head",
        cortexkit_role_compaction::setup::ModelRef::new("test", "model"),
        100_000,
        1000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    )
}
