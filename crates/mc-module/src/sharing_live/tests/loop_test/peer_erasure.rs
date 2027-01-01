use mc_share::{wire, Version};

use super::*;

#[tokio::test(start_paused = true)]
async fn refused_mail_is_rebuilt_after_an_incoming_permanent_deletion() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, live) = Node::new("writer", vec![1]);
            let seal = VaultSeal::new(node.vault.clone());
            seal.refresh(&*node.vault).await;
            let deletion = wire::encode_message(&seal, 1, &[Version::deleted("erased".into())])
                .await
                .unwrap();
            let task = task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            until(|| node.trace.idle.load(SeqCst)).await;

            *network.refuse_publish.lock().unwrap() = Some(deletion);
            node.insert("erased");
            until_deadline(Instant::now() + seconds(30), || {
                network.refused_publish.lock().unwrap().is_some()
                    && node.count("SELECT count(*) FROM memories WHERE global_id = 'erased'") == 0
            })
            .await;

            node.insert("next-edit");
            until_deadline(Instant::now() + seconds(30), || {
                node.count("SELECT count(*) FROM shared_rows WHERE id = 'next-edit' AND credit_number IS NOT NULL") == 1
            })
            .await;
            let refused = network.refused_publish.lock().unwrap().take().unwrap();
            let refused = wire::open_message(&seal, &refused).await.unwrap();
            assert!(refused.iter().any(|v| v.id() == "erased" && !v.content().is_deleted()));

            let mut hub = network.data.lock().await;
            let mail = hub.mailbox().await.unwrap();
            let mut saw_edit = false;
            for number in mail.first..=mail.last {
                let message = hub.message(number).await.unwrap().unwrap();
                for version in wire::open_message(&seal, &message.bytes).await.unwrap() {
                    assert!(version.id() != "erased" || version.content().is_deleted());
                    saw_edit |= version.id() == "next-edit";
                }
            }
            assert!(saw_edit);
            drop(hub);
            node.stop.send_replace(true);
            task.await.unwrap();
        })
        .await;
}

/// The text is gone from the log as well on the computer that only learns of
/// the deletion, without waiting until ordinary work writes the log over.
#[tokio::test(start_paused = true)]
async fn an_incoming_permanent_deletion_empties_the_log() {
    const SECRET: &str = "zqpeertextzq";
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, live) = Node::new("reader", vec![1]);
            let log = node.db.path.with_extension("db-wal");
            let copies = || {
                let bytes = std::fs::read(&log).unwrap_or_default();
                let needle = SECRET.as_bytes();
                bytes.windows(needle.len()).filter(|w| *w == needle).count()
            };
            node.insert("erased");
            node.db.with_connection(|conn| {
                conn.execute(
                    "UPDATE memories SET content = ?1 WHERE global_id = 'erased'",
                    [SECRET],
                )
                .unwrap()
            });
            let task =
                task::spawn_local(live.run(login(network.clone(), "reader"), TestClock::new()));
            until_deadline(Instant::now() + seconds(30), || {
                node.trace.idle.load(SeqCst)
            })
            .await;
            assert_eq!(
                node.count("SELECT count(*) FROM shared_rows WHERE id = 'erased'"),
                1
            );
            assert!(copies() > 0, "the log held no copy to begin with");

            let seal = VaultSeal::new(node.vault.clone());
            seal.refresh(&*node.vault).await;
            let deletion = wire::encode_message(&seal, 1, &[Version::deleted("erased".into())])
                .await
                .unwrap();
            network
                .data
                .lock()
                .await
                .publish("peer", "peer-delete", &deletion)
                .await
                .unwrap();
            network.arrivals.send_modify(|value| *value += 1);
            until_deadline(Instant::now() + seconds(30), || {
                node.count("SELECT count(*) FROM memories WHERE global_id = 'erased'") == 0
                    && copies() == 0
            })
            .await;
            node.stop.send_replace(true);
            task.await.unwrap();
        })
        .await;
}
