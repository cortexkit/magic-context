//! A runner may close messages up to the applied cut while the chat runs. The
//! closed messages come back with other part ids, and nothing else about the
//! session changes.

use super::*;
use cortexkit_role_compaction::SealedThrough;

/// `entry` as a runner serves it once it is closed: its part ids are block
/// positions, and its digest follows them.
fn closed(mut entry: Entry) -> Entry {
    for (index, part) in entry.parts.iter_mut().enumerate() {
        part.id = index.to_string();
    }
    entry.digest = cortexkit_role_compaction::read::entry_digest(
        entry.role.clone(),
        entry.notice.as_ref(),
        &entry.parts,
    );
    entry
}

/// A session of eight messages whose applied view cuts through the third,
/// with a stamp on the fifth, and the transcript as the runner serves it once
/// the first three are closed.
async fn cut_chat(dir: &std::path::Path) -> (Session, Client, Settings, Vec<Entry>) {
    let mut entries: Vec<_> = (1..=8).map(|n| text(n, &format!("m{n}"))).collect();
    let (mut session, client, settings) =
        head(dir, entries.clone(), &[((1, "m1"), (3, "m3"))]).await;
    let view = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(cut_through(&view), Some("m3"));
    assert!(session.publish(&client, view.clone()).await);
    let mut n = notice(&session, 1, entries.last().map(cursor));
    n.applied_view = Some(view.applied());
    session.notice(&client, &settings, n).await;
    assert_eq!(session.index.base(), 3);
    session.queued.insert(("m5".into(), "p".into()));
    for entry in &mut entries[..3] {
        *entry = closed(entry.clone());
    }
    *client.entries.lock().unwrap() = entries.clone();
    client.reads.lock().unwrap().clear();
    (session, client, settings, entries)
}

fn check_unchanged(session: &Session, client: &Client, version: u64, reads: usize) {
    assert!(session.index_ready);
    assert_eq!(session.index.base(), 3);
    assert_eq!(session.index.entries()[0].parts[0].id, "0");
    assert_eq!(session.index.entries()[1].parts[0].id, "p");
    assert_eq!(session.version, version);
    assert!(session.queued.contains(&("m5".into(), "p".into())));
    assert_eq!(client.reads.lock().unwrap().len(), reads, "read again");
}

#[tokio::test]
async fn a_setup_takes_the_closed_cut_message_without_starting_over() {
    for stated in [true, false] {
        let dir = scratch("sealed-setup");
        let (mut session, client, settings, entries) = cut_chat(&dir).await;
        let version = session.version;
        let (_, _, route, mut setup, _) = fixture();
        setup.newest = entries.last().map(cursor);
        setup.applied_view = session.latest.as_ref().map(View::applied);
        if stated {
            setup.sealed_through = Some(SealedThrough::new(3, "m3", 3));
        }
        let features = session.features;
        session
            .setup(&client, &settings, &route, &setup, features)
            .await;
        // One read checks the newest summary's last message, one follows from
        // the cut on. Unstated, the same copy is a changed transcript, which
        // costs another read of everything in use.
        check_unchanged(&session, &client, version, if stated { 2 } else { 3 });
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn a_notice_takes_the_closed_cut_message_without_reading_again() {
    for stated in [true, false] {
        let dir = scratch("sealed-notice");
        let (mut session, client, settings, entries) = cut_chat(&dir).await;
        let version = session.version;
        let mut n = notice(&session, 2, entries.last().map(cursor));
        n.applied_view = session.latest.as_ref().map(View::applied);
        n.entries = entries[2..].to_vec();
        if stated {
            n.sealed_through = Some(SealedThrough::new(3, "m3", 3));
        }
        session.notice(&client, &settings, n).await;
        check_unchanged(&session, &client, version, if stated { 0 } else { 1 });
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
