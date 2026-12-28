use super::*;
use sha2::{Digest, Sha256};

macro_rules! sample {
    ($name:literal) => {
        (
            $name,
            include_bytes!(concat!(
                "../../../mc-module/testdata/sidekick-module-stop-v1/",
                $name
            ))
            .as_slice(),
        )
    };
}

fn task(task: u64, state: &str) -> ReaderTask {
    ReaderTask {
        task,
        kind: "review".into(),
        model: "openai/fixture-model".into(),
        state: state.into(),
        steps: None,
        input_tokens: None,
        cached_input_tokens: None,
        cache_write_tokens: None,
        last_progress_at_ms: None,
    }
}

fn request(tasks: Vec<ReaderTask>) -> ReaderRequest {
    ReaderRequest {
        caller_session: "module-sidekick-session".into(),
        request_id: "sk_fixture_request".into(),
        started_at_ms: 1000,
        tasks,
        title: "Synthetic stop request".into(),
    }
}

#[test]
fn sidekick_module_stop_samples_decode_by_value() {
    const SUMS: &[u8] = sample!("SHA256SUMS").1;
    let sums = std::str::from_utf8(SUMS).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(SUMS)),
        "9052b3f1bf7918e86ea31acf3a32c31b935e209305647f4982bbca2e0773ecdb"
    );
    let (list_name, list) = sample!("list.json");
    let stops = [
        (
            sample!("stop-one.json"),
            request(vec![
                task(1, "running"),
                task(2, "stopped"),
                task(3, "running"),
            ]),
        ),
        (sample!("stop-all.json"), ended_request()),
        (sample!("repeat-after-end.json"), ended_request()),
    ];
    let refusals = [
        (
            &[
                sample!("wrong-module.json"),
                sample!("unknown.json"),
                sample!("expired.json"),
            ][..],
            RefusalCode::NotFound,
            "This module has no such Sidekick request, or it ended more than 10 minutes ago.",
        ),
        (
            &[
                sample!("fonso-refused.json"),
                sample!("worker-refused.json"),
                sample!("scoped-module-refused.json"),
                sample!("app-refused.json"),
            ][..],
            RefusalCode::NotPermitted,
            "Only the module that started a Sidekick request can list or stop it.",
        ),
        (
            &[
                sample!("empty-tasks.json"),
                sample!("repeated-task.json"),
                sample!("out-of-range-task.json"),
            ][..],
            RefusalCode::InvalidRequest,
            "The request doesn't fit this operation. Task numbers must exist in the Sidekick request, and each may appear only once.",
        ),
    ];
    assert_eq!(
        sums.lines().count(),
        1 + stops.len()
            + refusals
                .iter()
                .map(|(files, _, _)| files.len())
                .sum::<usize>()
    );
    let check_pin = |name, bytes: &[u8]| {
        let digest = format!("{:x}  {name}", Sha256::digest(bytes));
        assert!(
            sums.lines().any(|line| line == digest),
            "{name} differs from the recording"
        );
    };
    check_pin(list_name, list);
    assert_eq!(
        success::<ModuleRequests>(list),
        ModuleRequests {
            requests: vec![request(vec![
                task(1, "running"),
                task(2, "running"),
                task(3, "running")
            ])],
        },
        "{list_name}"
    );
    for ((name, bytes), expected) in stops {
        check_pin(name, bytes);
        assert_eq!(success::<ReaderRequest>(bytes), expected, "{name}");
    }
    for (files, code, message) in refusals {
        let expected = Refusal {
            code,
            message: message.into(),
        };
        for &(name, bytes) in files {
            check_pin(name, bytes);
            let Reply::Error { error } =
                serde_json::from_slice::<Reply<ReaderRequest>>(bytes).unwrap()
            else {
                panic!("{name} should be a refusal");
            };
            assert_eq!(error, expected, "{name}");
        }
    }
}

fn success<T: DeserializeOwned>(bytes: &[u8]) -> T {
    let Reply::Result { result } = serde_json::from_slice::<Reply<T>>(bytes).unwrap() else {
        panic!("expected a successful reply");
    };
    result
}

fn ended_request() -> ReaderRequest {
    request(vec![
        ReaderTask {
            steps: Some(1),
            input_tokens: Some(13),
            cached_input_tokens: Some(0),
            last_progress_at_ms: Some(2000),
            ..task(1, "answered")
        },
        task(2, "stopped"),
    ])
}
