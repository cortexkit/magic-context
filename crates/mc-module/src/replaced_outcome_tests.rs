//! What happens to a send that the runner knows only from its list of replaced
//! messages, after its store was exchanged: it answers `outcome_unknown` and
//! never says more. Such a send isn't repeated, and isn't taken for one that
//! never left. The answers are Model Runner's own
//! (`testdata/broca-replaced-outcome-v1-preview`).

use crate::client::ClientError;
use cortexkit_role_llm_runner::ops;
use sha2::{Digest, Sha256};

const SENT: &[u8] =
    include_bytes!("../testdata/broca-replaced-outcome-v1-preview/session.send.error.json");
const ASKED: &[u8] =
    include_bytes!("../testdata/broca-replaced-outcome-v1-preview/session.send_status.error.json");
const SUMS: &str = include_str!("../testdata/broca-replaced-outcome-v1-preview/SHA256SUMS");

#[test]
fn the_recorded_answers_are_the_ones_we_were_given() {
    for (name, body) in [
        ("session.send.error.json", SENT),
        ("session.send_status.error.json", ASKED),
    ] {
        let line = format!("{:x}  {name}", Sha256::digest(body));
        assert!(SUMS.lines().any(|known| known == line), "{line}");
    }
}

/// The answer to a repeated `session.send`.
pub(crate) fn of_a_send() -> ClientError {
    crate::transport::runner_refusal_from_wire_for_test(ops::SESSION_SEND, SENT)
}

/// The answer to `session.send_status`.
pub(crate) fn of_a_status() -> ClientError {
    crate::transport::runner_refusal_from_wire_for_test(ops::SESSION_SEND_STATUS, ASKED)
}
