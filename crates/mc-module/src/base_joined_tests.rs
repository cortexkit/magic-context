//! Base tests that exercise the database or the module that serves it.

#[path = "sqlite_checkpoint_tests.rs"]
pub(crate) mod sqlite_checkpoint_tests;
#[path = "storage_name_chat_tests.rs"]
pub(crate) mod storage_name_chat_tests;
#[path = "storage_name_tests.rs"]
pub(crate) mod storage_name_tests;
#[path = "tls_tests.rs"]
mod tls_tests;

mod strict_json {
    use crate::strict_json::*;
    use serde_json::Value;

    /// The compiled packs read the same through the strict reader and the
    /// integer step as through `serde_json`: neither repeats a key or writes a
    /// number with a fraction.
    #[test]
    fn the_compiled_manifests_read_exactly_as_before() {
        crate::memory_profile::embedded_packages(|name, ck, _| {
            let mut strict = from_slice(ck).unwrap();
            integral_numbers_as_integers(&mut strict);
            assert_eq!(
                strict,
                serde_json::from_slice::<Value>(ck).unwrap(),
                "{name}"
            );
        });
    }
}

mod tokens {
    use crate::index::Index;
    use crate::tokens::{
        self,
        tests::{result, with_rides},
    };
    use cortexkit_role_compaction::part::Delivered;
    use cortexkit_role_compaction::read::{Entry, Role};
    use cortexkit_role_compaction::tokens::TokenCount;

    #[test]
    fn ride_counts_in_another_family_are_estimated() {
        let part = with_rides(
            None,
            vec![Delivered::new("sender", "ride").with_tokens(TokenCount::new(9))],
        );
        let mut index = Index::default();
        index.extend_counted(
            [Entry::new(1, "m1", Role::Assistant, 0, vec![part])],
            Some("family-a"),
        );
        assert_eq!(result(&index.entries()[0].parts[0]), 1009);
        index.extend_counted([], Some("family-b"));
        let part = &index.entries()[0].parts[0];
        assert_eq!(tokens::part(part), 1008);
        assert_eq!(result(part), 1001);
    }

    #[test]
    fn ride_counts_without_a_family_are_estimated() {
        let part = with_rides(
            None,
            vec![Delivered::new("sender", "ride").with_tokens(TokenCount::new(9))],
        );
        let mut index = Index::default();
        index.extend([Entry::new(1, "m1", Role::Assistant, 0, vec![part])]);
        let part = &index.entries()[0].parts[0];
        assert_eq!(tokens::part(part), 1008);
        assert_eq!(result(part), 1001);
    }
}
