use serde::Deserialize;

use super::*;
use crate::client::EntorhinalRefusal;

use super::super::{cleanup, unmanaged};

#[derive(Deserialize)]
struct Exchange {
    principal: String,
    method: String,
    params: Value,
    reply: Value,
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/ento-unmanaged-projects-v1")
}

fn exchange(file: &str) -> Exchange {
    let bytes = std::fs::read(fixtures().join(file)).unwrap();
    let [entry] = serde_json::from_slice::<[Exchange; 1]>(&bytes).unwrap();
    entry
}

impl Exchange {
    fn response(&self, body: &[u8]) -> Result<Vec<u8>, EntorhinalRefusal> {
        // The daemon supplies the principal separately from the request body.
        // Thalamus-only calls supply reply examples, not our request contract.
        if self.principal == "reserved:magic-context" {
            assert_eq!(
                serde_json::from_slice::<Value>(body).unwrap(),
                json!({
                    "method": self.method, "params": self.params,
                })
            );
        }
        if self.reply.get("result").is_some() {
            Ok(serde_json::to_vec(&self.reply).unwrap())
        } else {
            Err(EntorhinalRefusal {
                code: self.reply["code"].as_str().unwrap().into(),
                message: self.reply["message"].as_str().unwrap().into(),
                detail: self
                    .reply
                    .get("detail")
                    .filter(|detail| !detail.is_null())
                    .cloned(),
            })
        }
    }

    async fn ensure(&self) -> Result<Ensured, Refusal> {
        unmanaged::ensure(self.params["path"].as_str().unwrap(), |body| async move {
            Some(self.response(&body))
        })
        .await
    }

    async fn remove(&self, ids: &[String]) -> Result<Removed, Refusal> {
        unmanaged::remove(ids, |body| async move { Some(self.response(&body)) }).await
    }
}

#[tokio::test]
async fn app_move_names_the_projects_service_when_it_is_too_old() {
    let refused = || {
        Some(Err(EntorhinalRefusal {
            code: "unknown_method".into(),
            message: "unknown method project.ensure_unmanaged".into(),
            detail: None,
        }))
    };
    let error = unmanaged::ensure("/work/garden", |_| async { refused() })
        .await
        .unwrap_err();
    assert_eq!(error.code, "part_too_old");
    assert!(error.message.contains("ck upgrade"), "{}", error.message);
    assert_eq!(error.detail, Some(json!({"part": "entorhinal"})));
}

#[test]
fn app_move_entorhinal_recordings_match_the_published_checksums() {
    use sha2::{Digest, Sha256};
    let root = fixtures();
    let names = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            name.ends_with(".json").then_some(name)
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(names.len(), 17);
    let actual = names
        .into_iter()
        .map(|name| {
            let body = std::fs::read(root.join(&name)).unwrap();
            serde_json::from_slice::<Vec<Exchange>>(&body).unwrap();
            format!("{:x}  {name}\n", Sha256::digest(body))
        })
        .collect::<String>();
    assert_eq!(
        actual,
        std::fs::read_to_string(root.join("SHA256SUMS")).unwrap()
    );
}

#[tokio::test]
async fn app_move_entorhinal_client_replays_recorded_ensure_requests_and_replies() {
    for (name, principal, id, unmanaged, created) in [
        (
            "ensure-created.json",
            "reserved:magic-context",
            "pj-0000000000000001",
            true,
            true,
        ),
        (
            "ensure-opened-existing.json",
            "reserved:thalamus-harness",
            "pj-0000000000000001",
            true,
            false,
        ),
        (
            "ensure-managed.json",
            "reserved:thalamus-harness",
            "pj-managed",
            false,
            false,
        ),
    ] {
        let exchange = exchange(name);
        assert_eq!(exchange.principal, principal);
        let reply = exchange.ensure().await.unwrap();
        assert_eq!(reply.project_id, id);
        assert_eq!(reply.path, exchange.params["path"]);
        assert_eq!((reply.unmanaged, reply.created), (unmanaged, created));
    }
    let missing = exchange("ensure-missing.json").ensure().await.unwrap_err();
    assert_eq!(missing.code, "root_not_found");
    assert_eq!(missing.detail, None);
    let excluded = exchange("ensure-excluded-home.json")
        .ensure()
        .await
        .unwrap_err();
    assert_eq!(excluded.code, "unmanaged_folder_excluded");
    assert_eq!(excluded.detail, Some(json!({"reason":"home"})));

    // The served recordings do not include a file in place of a directory.
    let synthetic_not_a_directory = Exchange {
        principal: "reserved:magic-context".into(),
        method: "project.ensure_unmanaged".into(),
        params: json!({"path":"/fixture/a-file"}),
        reply: json!({"code":"not_a_directory","message":"this path is not a directory","detail":null}),
    };
    assert_eq!(
        synthetic_not_a_directory.ensure().await.unwrap_err().code,
        "not_a_directory"
    );
}

#[tokio::test]
async fn app_move_give_up_counts_recorded_kept_projects_even_after_restart() {
    for interrupted in [false, true] {
        let exchange = exchange("remove-unmanaged-mixed.json");
        assert_eq!(exchange.principal, "reserved:magic-context");
        let ids: Vec<String> =
            serde_json::from_value(exchange.params["project_ids"].clone()).unwrap();
        let reply = exchange.remove(&ids).await.unwrap();
        assert_eq!(reply.removed, ["pj-0000000000000002"]);
        assert_eq!(
            reply
                .kept
                .iter()
                .map(|p| p.reason.as_str())
                .collect::<Vec<_>>(),
            ["opened", "managed", "not_found"]
        );

        let f = Fixture::new();
        f.legacy();
        let engine = f.engine();
        start(&engine).await;
        let mut totals = state::load(&f.dest(), ID).unwrap().unwrap().totals;
        totals.created.extend(ids.iter().cloned());
        f.dest()
            .execute(
                "UPDATE app_moves SET totals=?1 WHERE move_id=?2",
                params![state::encode(&totals).unwrap(), ID],
            )
            .unwrap();
        assert_eq!(ask(&engine, "give_up").await["move"]["step"], "removing");
        if interrupted {
            cleanup::record_projects(&f.db.path, ID, reply).unwrap();
        } else {
            *f.fake.removal_reply.lock().unwrap() = Some(reply);
        }
        drop(engine);
        let status = run(&f.engine()).await;
        assert_eq!(status["state"], "given_up", "{status}");
        assert_eq!(
            status["left"],
            json!([
                {"kind":"project","reason":"opened","count":1},
                {"kind":"project","reason":"managed","count":1},
            ])
        );
        let sent: BTreeSet<_> = f.fake.removed.lock().unwrap().iter().cloned().collect();
        assert_eq!(
            sent,
            if interrupted {
                BTreeSet::new()
            } else {
                ids.into_iter().collect()
            }
        );
    }
}
