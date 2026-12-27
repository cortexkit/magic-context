use std::sync::LazyLock;

pub const SYSTEM: &str =
    include_str!("../../../mc-module/src/memory_profile/stretch-prompts/system.md");
pub const FIRST: &str =
    include_str!("../../../mc-module/src/memory_profile/stretch-prompts/first-message.md");
pub const SHORTEN: &str =
    include_str!("../../../mc-module/src/memory_profile/stretch-prompts/shorten.md");

/// Raise this when a prompt change should write every stored stretch text again once.
/// Leave it alone for wording fixes that should only affect future writes.
pub const STRETCH_PROMPT_EPOCH: u64 = 2;

/// The base profile's stretch prompts are bundled privately by ck-mc, not
/// read from installed memory profile packages.
pub fn stretch_prompts() -> (&'static str, &'static str, &'static str) {
    static USER: LazyLock<(String, String)> = LazyLock::new(|| {
        (
            FIRST.replace("{{ summaries }}", "⟦summaries⟧"),
            SHORTEN.replace("{{ over }}", "⟦over⟧"),
        )
    });
    (SYSTEM, &USER.0, &USER.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stretch_prompts_match_the_reviewed_bytes_except_placeholders() {
        let (system, first, shorten) = stretch_prompts();
        assert!(first.contains("⟦summaries⟧"));
        assert!(shorten.contains("⟦over⟧"));
        // A prompt edit must decide whether existing texts should be rewritten.
        assert_eq!(STRETCH_PROMPT_EPOCH, 2);
        // Deliberate prompt changes update their pinned hashes in the same commit.
        for (text, hash) in [
            (
                system.to_owned(),
                "4371806767fcee73065fa96f13a8774a7572eb6420ed43a4bd30714495877980",
            ),
            (
                first.replace("⟦summaries⟧", "{{ summaries }}"),
                "452d7492abaffe0d81632eadd680200c89cab04cd021b4f2f6183e3d63bd1a1d",
            ),
            (
                shorten.replace("⟦over⟧", "{{ over }}"),
                "79c7154584c8c8927eccf004443661654e81fd09919d235cc12c9b092507140f",
            ),
        ] {
            assert_eq!(super::super::sha256(text.as_bytes()), hash);
        }
    }
}
