//! Wire compatibility with recorded terminal waits.

use crate::summary::account_wait::{AccountWait, SendKind};
use cortexkit_role_llm_runner::awaits::{AwaitAction, AwaitParty, RunAwaits};
use cortexkit_role_llm_runner::run::{states, RunError, RunReason, RunResult, RunStatus};
use cortexkit_role_llm_runner::wire::read_reply;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::Path;

pub(super) const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/account-waits-v2");
const HARNESSES: [&str; 3] = ["claude-code", "opencode2", "pi"];
const SUFFIXES: [&str; 3] = [
    "waiting-for-account-run-status",
    "sign-in-needed-run-status",
    "sign-in-needed-run-result",
];

fn bytes(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(ROOT).join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn read<T: DeserializeOwned>(body: &[u8]) -> Result<T, String> {
    // The recorded operation body is the result member of a runner reply.
    let mut envelope = br#"{"result":"#.to_vec();
    envelope.extend_from_slice(body);
    envelope.push(b'}');
    read_reply(&envelope).map_err(|error| format!("{error:?}"))
}

#[test]
fn account_wait_v2_bodies_decode() {
    let sums = bytes("SHA256SUMS");
    let listed: BTreeSet<_> = std::str::from_utf8(&sums)
        .unwrap()
        .lines()
        .map(|line| {
            let (expected, name) = line.split_once("  ").unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(bytes(name))), expected);
            name.to_owned()
        })
        .collect();
    let expected: BTreeSet<_> = HARNESSES
        .into_iter()
        .flat_map(|harness| SUFFIXES.map(|suffix| format!("{harness}-{suffix}.json")))
        .collect();
    assert_eq!(listed, expected);

    let mut refused = Vec::new();
    for name in expected {
        let body = bytes(&name);
        let decoded = if name.ends_with("run-result.json") {
            read::<RunResult>(&body).map(|result| (result.state, result.awaits, result.error))
        } else {
            read::<RunStatus>(&body).map(|status| (status.state, status.awaits, status.error))
        };
        let (state, wait, error) = match decoded {
            Ok(decoded) => decoded,
            Err(error) => {
                println!("V2 {name}: refused: {error}");
                refused.push(name);
                continue;
            }
        };
        let wait = wait.unwrap_or_else(|| panic!("{name}: decoded without awaits"));
        if name.contains("waiting-for-account") {
            assert_eq!(state, states::ACTIVE, "{name}");
            assert_eq!(wait.party, AwaitParty::Runner, "{name}");
            assert_eq!(
                wait.reason,
                Some(RunReason::Unknown("account_selection_unavailable".into())),
                "{name}"
            );
            assert!(error.is_none(), "{name}");
            println!(
                "V2 {name}: decoded active, runner, account_selection_unavailable, next_ms={}",
                wait.next_ms.expect("runner wait reports a retry time")
            );
        } else {
            assert_eq!(state, states::ERROR, "{name}");
            assert_eq!(wait.party, AwaitParty::Person, "{name}");
            assert_eq!(wait.person.unwrap().action, AwaitAction::SignIn, "{name}");
            let error = error.unwrap();
            assert_eq!(error.provider_code, "auth_required", "{name}");
            println!("V2 {name}: decoded error, person, sign_in, auth_required");
        }
    }
    assert!(refused.is_empty(), "refused replies: {refused:?}");
}

#[test]
fn account_wait_v2_explicit_party_wins_over_the_error_code() {
    let mut result: RunResult = read(&bytes("opencode2-sign-in-needed-run-result.json")).unwrap();
    let person = result.awaits.take().unwrap();
    let classifies_as_wait =
        |result: &RunResult| AccountWait::of_person(result, SendKind::TurnOne, 100).is_some();

    assert!(
        classifies_as_wait(&result),
        "derive person when awaits is absent"
    );
    for party in [AwaitParty::Caller, AwaitParty::Nobody] {
        result.awaits = Some(RunAwaits::new(party, 100));
        assert!(
            AccountWait::of_ended_run(&result, SendKind::TurnOne, 100).is_none(),
            "do not derive a person wait when the runner names another party"
        );
    }

    result.error = Some(RunError::new(
        "provider",
        "ordinary error",
        "provider_error",
    ));
    result.awaits = None;
    assert!(!classifies_as_wait(&result));
    result.awaits = Some(person);
    assert!(classifies_as_wait(&result), "an explicit person wait wins");
}
