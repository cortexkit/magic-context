use cortexkit_role_compaction::media::{
    render_media_note, MediaCount, MediaKind, MediaLimit, MediaLimits, MediaLongEdge,
    MediaNoteReason, MediaOver,
};
use cortexkit_role_compaction::part::{body_digest, PartBody};
use cortexkit_role_compaction::read::{entry_digest, Entry};
use cortexkit_role_compaction::ride::{RideAnswer, RideCause, RideRequest};
use cortexkit_role_compaction::setup::SetupRequest;
use cortexkit_role_compaction::{ops, wire};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;

use super::{sample, COMPACTION};

fn decode<T: DeserializeOwned>(body: &[u8], op: &str) -> Result<T, wire::Refusal> {
    // Handler::compaction splits the method from its params before decoding the request.
    let (method, params) = wire::decode(body)?;
    assert_eq!(method, op);
    wire::params(params)
}

#[test]
fn setup_requests_keep_their_full_and_count_only_limits() {
    for (name, expected) in [
        (
            "setup-media-limits-request.json",
            MediaLimits::new()
                .with_count(MediaCount::new(
                    30,
                    Some(vec![MediaKind::Document, MediaKind::Image]),
                ))
                .with_long_edge_above(vec![
                    MediaLongEdge::new(10, 2048),
                    MediaLongEdge::new(20, 1024),
                ])
                .with_request_bytes(20_000_000),
        ),
        (
            "setup-media-count-request.json",
            MediaLimits::new().with_count(MediaCount::new(30, None)),
        ),
    ] {
        let setup: SetupRequest = decode(&sample(COMPACTION, name), ops::COMPACTION_SETUP)
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        assert_eq!(setup.rules.media, Some(expected), "{name}");
        assert_eq!(
            setup.detects,
            [RideCause::ModelChange, RideCause::MediaOverLimit],
            "{name}"
        );
    }
}

#[test]
fn ride_requests_keep_causes_and_reported_measurements() {
    for (name, cause, measurements) in [
        (
            "ride-media-over-limit-request.json",
            RideCause::MediaOverLimit,
            Some(vec![
                MediaOver::new(MediaLimit::Count, Some(10), Some(12)),
                MediaOver::new(MediaLimit::RequestBytes, None, Some(22_000_000)),
            ]),
        ),
        (
            "ride-media-model-change-request.json",
            RideCause::ModelChange,
            None,
        ),
    ] {
        let ride: RideRequest = decode(&sample(COMPACTION, name), ops::COMPACTION_RIDE)
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        assert_eq!(ride.causes, [cause], "{name}");
        assert_eq!(ride.media_over, measurements, "{name}");
        assert_eq!(
            ride.conditions.rules.media,
            Some(MediaLimits::new().with_count(MediaCount::new(10, None))),
            "{name}"
        );
    }
}

#[test]
fn ride_answer_is_the_modules_nothing_body() {
    let body: Value =
        serde_json::from_slice(&sample(COMPACTION, "ride-media-over-limit-answer.json")).unwrap();
    assert_eq!(serde_json::to_value(RideAnswer::Nothing).unwrap(), body);
}

#[derive(Deserialize)]
struct ValidationCase {
    request: Value,
    refusal: Value,
}

fn check_refusals<T: DeserializeOwned + std::fmt::Debug>(name: &str, op: &str) {
    let cases: Vec<ValidationCase> = serde_json::from_slice(&sample(COMPACTION, name)).unwrap();
    assert_eq!(cases.len(), 3, "{name}");
    for (index, case) in cases.into_iter().enumerate() {
        let result = decode::<T>(&serde_json::to_vec(&case.request).unwrap(), op);
        let refusal = result.expect_err("the recorded invalid request was accepted");
        assert_eq!(
            serde_json::to_value(refusal).unwrap(),
            case.refusal,
            "{name} case {index}"
        );
    }
}

#[test]
fn validation_requests_produce_the_recorded_refusals() {
    check_refusals::<SetupRequest>("validation-media.json", ops::COMPACTION_SETUP);
    check_refusals::<RideRequest>("validation-media-over.json", ops::COMPACTION_RIDE);
}

#[derive(Deserialize)]
struct NoteExample {
    mime: String,
    note: String,
    reason: MediaNoteReason,
    sha256: cortexkit_role_compaction::Digest,
    size: u64,
}

#[test]
fn media_note_examples_keep_raw_sizes_and_match_the_contract_renderer() {
    use MediaNoteReason::{Modality, RequestCap, TooLarge};

    let notes: Vec<NoteExample> =
        serde_json::from_slice(&sample(COMPACTION, "media-notes.json")).unwrap();
    let expected = [
        ("image/png", 13_452, RequestCap),
        ("application/pdf", 5_000_000, RequestCap),
        ("audio/wav", 1_024, RequestCap),
        ("image/jpeg", 8_000_000, TooLarge),
        ("video/mp4", 76_543, Modality),
    ];
    assert_eq!(notes.len(), expected.len());
    for (note, expected) in notes.into_iter().zip(expected) {
        assert_eq!((note.mime.as_str(), note.size, note.reason), expected);
        assert_eq!(
            render_media_note(
                &note.mime,
                note.size,
                note.sha256.as_bytes().expect("hex SHA-256"),
                note.reason
            ),
            note.note
        );
    }
}

#[derive(Deserialize)]
struct DigestExample {
    before: Entry,
    after: Entry,
}

#[test]
fn checksum_example_documents_sizes_and_digests_not_a_transcript_update() {
    let DigestExample { before, after } =
        serde_json::from_slice(&sample(COMPACTION, "checksum-media-backfill.json")).unwrap();
    assert_eq!((before.mid.as_str(), before.ordinal), ("message-image", 1));
    assert_eq!((after.mid.as_str(), after.ordinal), ("message-image", 1));
    let [before_text, before_file] = before.parts.as_slice() else {
        panic!("expected text and file before sizes")
    };
    let [after_text, after_file] = after.parts.as_slice() else {
        panic!("expected text and file after sizes")
    };
    assert_eq!(before_text, after_text);
    assert_eq!(before_file.id, after_file.id);
    assert_ne!(before_file.digest, after_file.digest);
    assert_ne!(before.digest, after.digest);
    for (entry, part, expected) in [
        (&before, before_file, (None, None, None)),
        (&after, after_file, (Some(13_452), Some(640), Some(480))),
    ] {
        let PartBody::File(file) = &part.body else {
            panic!("expected a file part")
        };
        assert_eq!(file.mime, "image/png");
        assert_eq!((file.size, file.width, file.height), expected);
        assert_eq!(part.digest, body_digest(part.seal.clone(), &part.body));
        assert_eq!(
            entry.digest,
            entry_digest(entry.role.clone(), entry.notice.as_ref(), &entry.parts)
        );
    }
}
