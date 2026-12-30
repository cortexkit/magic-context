use super::*;

#[test]
fn a_single_message_includes_the_widest_epoch_and_accepts_the_exact_bound() {
    let header = serde_json::to_vec(&Header {
        v: FORMAT,
        key_epoch: u64::MAX,
        file: None,
        line: None,
        created: None,
        at: None,
        at_id: None,
        chain: None,
    })
    .unwrap();
    assert!(std::str::from_utf8(&header)
        .unwrap()
        .contains("18446744073709551615"));
    let budget = MAX_MESSAGE - 4 - header.len() - MAX_SEAL_GROWTH;
    assert!(bounded_message_fits(header.len(), budget));
    assert!(!bounded_message_fits(header.len(), budget + 1));
}

#[test]
fn fit_uses_the_compressed_singleton_not_the_length_of_its_text() {
    let mut state = 0x1234_5678_9abc_def0_u64;
    let noise: String = (0..256 * 1024)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(33 + (state % 90) as u8)
        })
        .collect();
    let version = |text: &str| crate::tests::body("a", crate::Rank::default(), text, &[]);
    assert!(singleton_fits(&version(&"a".repeat(noise.len()))).unwrap());
    assert!(!singleton_fits(&version(&noise)).unwrap());
}
