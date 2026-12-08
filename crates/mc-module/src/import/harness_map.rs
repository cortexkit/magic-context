//! Map listing harnesses to the Magic Context 0.49 harnesses that own their data.

/// Old store payload harnesses, in precedence order. The highest assigned
/// tag number is read across the whole session, without this filter.
pub const HARNESS_MAP: [(&str, &[&str]); 3] = [
    ("opencode2", &["opencode2", "opencode"]),
    ("pi", &["pi"]),
    ("oh-my-pi", &["omp"]),
];

pub fn stored_harnesses(listing_harness: &str) -> Option<&'static [&'static str]> {
    HARNESS_MAP
        .iter()
        .find_map(|&(listing, stored)| (listing == listing_harness).then_some(stored))
}
