use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;

const HISTORY: &[u8] =
    include_bytes!("../../../testdata/entorhinal-hub-join-v1.2/join-history.json");
const SUMS: &[u8] = include_bytes!("../../../testdata/entorhinal-hub-join-v1.2/SHA256SUMS");

#[test]
fn join_history_samples_pin_every_recorded_reply_and_decode_all_five_cases() {
    assert_eq!(
        format!("{:x}", Sha256::digest(SUMS)),
        "56045c555ba8a6f5797aade7c3ed17f9c2ab8dd0008d2d15bd8c0fce560115d9"
    );
    let checksum = format!("{:x}  join-history.json", Sha256::digest(HISTORY));
    assert!(std::str::from_utf8(SUMS)
        .unwrap()
        .lines()
        .any(|line| line == checksum));
    let examples: Vec<Value> = serde_json::from_slice(HISTORY).unwrap();
    let decoded: Vec<_> = examples
        .iter()
        .map(|sample| {
            assert_eq!(sample["op"], OP);
            assert_eq!(sample["request"], json!({}));
            let joins = decode(&serde_json::to_vec(&sample["reply"]).unwrap()).unwrap();
            assert_eq!(
                serde_json::to_value(&joins).unwrap(),
                sample["reply"]["result"]["joins"]
            );
            joins
        })
        .collect();
    assert_eq!(examples.len(), 5);
    assert!(decoded[0].is_empty());
    assert!(decoded[1][0].id_changes.is_empty());
    assert_eq!(
        decoded[2][0]
            .id_changes
            .iter()
            .map(|pair| pair.kind)
            .collect::<Vec<_>>(),
        [Kind::Project, Kind::Agent]
    );
    assert_eq!(decoded[3], decoded[4]);
    assert_eq!(
        decoded[4].iter().map(|join| join.seq).collect::<Vec<_>>(),
        [1, 2]
    );
}

#[test]
fn join_history_unknown_members_missing_members_and_bad_order_are_unknown() {
    let examples: Vec<Value> = serde_json::from_slice(HISTORY).unwrap();
    let complete = examples[3]["reply"].clone();
    for (where_, member) in [
        ("", "result"),
        ("/result", "incarnation"),
        ("/result", "joins"),
        ("/result/joins/0", "seq"),
        ("/result/joins/0", "done_at_ms"),
        ("/result/joins/0", "hub_id"),
        ("/result/joins/0", "id_changes"),
        ("/result/joins/0/id_changes/0", "kind"),
        ("/result/joins/0/id_changes/0", "old_id"),
        ("/result/joins/0/id_changes/0", "new_id"),
    ] {
        let mut missing = complete.clone();
        missing
            .pointer_mut(where_)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(member)
            .unwrap();
        assert_eq!(
            decode(&serde_json::to_vec(&missing).unwrap()),
            None,
            "{missing}"
        );
        let mut extra = complete.clone();
        extra
            .pointer_mut(where_)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("future".into(), json!(true));
        assert_eq!(
            decode(&serde_json::to_vec(&extra).unwrap()),
            None,
            "{extra}"
        );
    }
    let mut reversed = complete.clone();
    reversed["result"]["joins"]
        .as_array_mut()
        .unwrap()
        .reverse();
    assert_eq!(decode(&serde_json::to_vec(&reversed).unwrap()), None);
    let mut duplicate = complete.clone();
    duplicate["result"]["joins"][1]["seq"] = json!(1);
    assert_eq!(decode(&serde_json::to_vec(&duplicate).unwrap()), None);
    let mut invalid_pair = complete;
    invalid_pair["result"]["joins"][0]["id_changes"][0]["new_id"] = json!("");
    assert_eq!(decode(&serde_json::to_vec(&invalid_pair).unwrap()), None);
    assert_eq!(decode(b"invalid JSON"), None);
}

#[test]
fn join_history_warns_once_per_observer_even_if_the_conflict_changes() {
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let conn = ContextDb::fresh_in_memory();
    let observer = Observation::default();
    let log = Sink::default();
    let sink = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_writer(move || sink.clone())
        .finish();
    let missing = Some(Divergence {
        seq: 1,
        form: Form::Missing,
    });
    let changed = Some(Divergence {
        seq: 2,
        form: Form::DifferentStamp,
    });
    tracing::subscriber::with_default(subscriber, || {
        observer.update(&conn, missing);
        observer.update(&conn, missing);
        observer.update(&conn, changed);
        observer.update(&conn, None);
        observer.update(&conn, changed);
        Observation::default().update(&conn, changed);
    });
    let bytes = log.0.lock().unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert_eq!(
        text.matches("its store may have been restored").count(),
        2,
        "{text}"
    );
}
