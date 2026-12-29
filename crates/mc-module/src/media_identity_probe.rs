//! Byte identity of views and transcript reads with no stated media limits.

use super::*;
use cortexkit_role_compaction::part::{
    Attachment, AttachmentItem, FileMedia, ToolPart, ToolStatus,
};
use cortexkit_role_compaction::ride::RideCause;
use sha2::{Digest, Sha256};
use std::io::Write;

pub(super) fn img(size: Option<u64>) -> FileMedia {
    FileMedia::inline("image/png", size)
}

fn pdf(size: Option<u64>) -> FileMedia {
    FileMedia::inline("application/pdf", size)
}

fn user_media(at: u64, files: Vec<FileMedia>) -> Entry {
    let mut parts = vec![Part::new(
        "p",
        PartBody::Text {
            text: format!("look at {at}").into(),
        },
    )
    .with_tag(at)];
    for (i, file) in files.into_iter().enumerate() {
        parts.push(Part::new(format!("f{i}"), PartBody::File(file)));
    }
    Entry::new(at, format!("user-{at}"), Role::User, at, parts)
}

fn reply(at: u64) -> Entry {
    Entry::new(
        at,
        format!("reply-{at}"),
        Role::Assistant,
        at,
        vec![Part::new(
            "p",
            PartBody::Text {
                text: format!("reply {at} {}", "x".repeat(200)).into(),
            },
        )
        .with_tag(at)],
    )
}

pub(super) fn tool_result(at: u64, name: &str, output: &str, files: Vec<FileMedia>) -> Entry {
    let attachments = files
        .into_iter()
        .enumerate()
        .map(|(i, file)| Attachment::new(format!("a{i}"), AttachmentItem::File(file)))
        .collect();
    let tool = ToolPart::new(
        format!("call-{at}"),
        name,
        serde_json::json!({ "at": at }),
        ToolStatus::Completed,
    )
    .with_output(output)
    .with_output_bytes(output.len() as u64)
    .with_attachments(attachments);
    Entry::new(
        at,
        format!("tool-{at}"),
        Role::Assistant,
        at,
        vec![Part::new("p", PartBody::Tool(tool)).with_tag(at)],
    )
}

/// What a notice read would have filled: the full output of every tool part.
pub(super) fn fill_outputs(session: &mut Session, entries: &[Entry]) {
    for entry in entries {
        for part in &entry.parts {
            if let PartBody::Tool(tool) = &part.body {
                if let Some(output) = tool.output.clone() {
                    session
                        .image_outputs
                        .insert((entry.mid.clone(), part.id.clone()), output);
                }
            }
        }
    }
}

fn identity_entries() -> Vec<Entry> {
    vec![
        text(1, "task"),
        user_media(2, vec![img(Some(10_000))]),
        reply(3),
        tool_result(
            4,
            "read",
            "out-4 text",
            vec![img(Some(10_000)), pdf(Some(5_000)), img(None)],
        ),
        reply(5),
        tool_result(6, "shot", "", vec![img(Some(20_000))]),
        text(7, "note-7"),
        reply(8),
        user_media(9, vec![img(Some(12_000)), pdf(Some(3_000))]),
        reply(10),
        text(11, "note-11"),
        user_media(12, vec![img(Some(8_000))]),
        // The three newest tool calls set the boundary for keeping recent
        // results. All the media above are older than that boundary.
        tool_result(13, "hash", "h", vec![]),
        tool_result(14, "stat", "s", vec![]),
        tool_result(15, "schema", "c", vec![]),
        text(16, "latest"),
    ]
}

fn ride_of(session: &Session, causes: Vec<RideCause>) -> RideRequest {
    let mut ride = RideRequest::new(causes, 1_000, session.conditions.clone());
    ride.applied_view = session.latest.as_ref().map(View::applied);
    ride
}

/// The same ride sequence, for a given stated rule set.
fn identity_rides(rules: ProviderRules, protected: Option<u64>) -> Vec<(String, Option<View>)> {
    let (old, client, route, mut setup, mut settings) = fixture();
    setup.rules = rules;
    let mut session = Session::new(&route, &setup, old.features, None);
    settings.protected_tokens = protected;
    let entries = identity_entries();
    session.index.extend(entries.clone());
    *client.entries.lock().unwrap() = entries.clone();
    fill_outputs(&mut session, &entries);
    session.queued = [
        ("reply-8".to_string(), "p".to_string()),
        ("note-7".to_string(), "p".to_string()),
    ]
    .into();
    let mut out = Vec::new();
    let ride = ride_of(&session, vec![RideCause::SurfaceChange]);
    out.push(("v1".to_string(), session.ride(&settings, &ride)));
    let more = vec![reply(17), text(18, "more")];
    session.index.extend(more.clone());
    client.entries.lock().unwrap().extend(more);
    session.queued = [("note-11".to_string(), "p".to_string())].into();
    let ride = ride_of(&session, vec![RideCause::SurfaceChange]);
    out.push(("v2".to_string(), session.ride(&settings, &ride)));
    let mut ride = ride_of(&session, vec![RideCause::OverLimit]);
    ride.request_tokens = Some(150_000);
    out.push(("v3".to_string(), session.ride(&settings, &ride)));
    out
}

fn record(dump: &mut Vec<u8>, label: &str, value: &impl serde::Serialize) {
    let text = serde_json::to_string(value).unwrap();
    writeln!(dump, "{label}\t{text}").unwrap();
}

#[tokio::test]
async fn media_identity_without_limits_preserves_the_original_strips() {
    let mut dump = Vec::new();
    for (label, protected) in [("tail0", Some(0)), ("tailbig", Some(99_000))] {
        let rides = identity_rides(
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            protected,
        );
        for (name, view) in rides {
            record(&mut dump, &format!("ride-{label}-{name}"), &view);
        }
    }

    let (mut session, client, _, _, settings) = fixture();
    let entries = identity_entries();
    session.index.extend(entries.clone());
    *client.entries.lock().unwrap() = entries.clone();
    session.queued = [
        ("reply-8".to_string(), "p".to_string()),
        ("note-7".to_string(), "p".to_string()),
    ]
    .into();
    let mut refresh = notice(&session, 1, session.index.cursor());
    refresh.conditions.last_prompt_tokens = Some(75_000);
    refresh.entries = vec![entries.last().unwrap().clone()];
    session.notice(&client, &settings, refresh).await;
    record(
        &mut dump,
        "notice-offered",
        &*client.offered.lock().unwrap(),
    );
    record(
        &mut dump,
        "notice-reads",
        &format!("{:?}", client.reads.lock().unwrap()),
    );
    let outputs: Vec<_> = session.image_outputs.keys().cloned().collect();
    record(&mut dump, "notice-outputs-read", &outputs);

    // The second low-pressure ride keeps the original image strips instead
    // of sweeping both tool results. The other ride and notice records are
    // byte-identical to the replay before that sweep was removed.
    assert_eq!(
        format!("{:x}", Sha256::digest(&dump)),
        "d4c7ea2856f19dcf60a62453fde50ea2d5da7a8207cc79fd96f034029f80c541"
    );
}
