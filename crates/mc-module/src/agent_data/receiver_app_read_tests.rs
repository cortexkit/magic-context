//! The app reads of a session an agent-data cut installed here, before the
//! session's first Setup: they know the session from its activation on,
//! also after a restart, and answer its summaries from `mc.db`. The
//! machine the session moved away from still refuses it `session_moved`,
//! and a session no store holds is still not found.

use super::*;

const LOCAL: &str = "s1";

fn named(session: &str) -> Value {
    json!({"runner": RUNNER, "harness": HARNESS, "session": session})
}

/// The session moved from `sender` to `receiver` and activated there, with
/// no Setup since.
async fn installed() -> (Machine, Machine) {
    let (sender, receiver) = machines(&[LOCAL]);
    seed(&sender.conn(), LOCAL, PROJECT);
    sender.send_out(CUT, &[LOCAL]).await;
    receiver.op("import", CUT, &[LOCAL]).await.unwrap();
    sender.release(CUT, &[LOCAL], "machine-b").await;
    receiver.op("activate", CUT, &[LOCAL]).await.unwrap();
    (sender, receiver)
}

async fn read(machine: &Machine, method: &str, params: Value) -> Result<Value, String> {
    read_session(machine, LOCAL, method, params).await
}

async fn read_session(
    machine: &Machine,
    session: &str,
    method: &str,
    mut params: Value,
) -> Result<Value, String> {
    params["session"] = named(session);
    machine
        .module
        .app_request(method, params)
        .await
        .map_err(|refusal| refusal.code)
}

/// What the reads answer for the installed session: its summaries from
/// `mc.db` ([`seed`] writes two, the first naming `m-a` as its first
/// message), and not ready for the parts only a Setup makes.
async fn assert_served_from_store(machine: &Machine) {
    let states = read(
        machine,
        "context.states",
        json!({"message_ids": ["m-a", "unseen"]}),
    )
    .await
    .unwrap();
    assert_eq!(states["state"], "ready");
    assert_eq!(states["messages"][0]["state"], "summarized");
    assert_eq!(states["messages"][0]["compartment_id"], "1");
    assert_eq!(states["messages"][1]["state"], "outside");
    assert_eq!(states["messages"][1]["outside_reason"], "not_indexed");
    assert_eq!(states["compartments"][0]["compartment_id"], "1");

    let compartment = read(
        machine,
        "context.compartment",
        json!({"compartment_id": "2"}),
    )
    .await
    .unwrap();
    assert_eq!(compartment["compartment"]["title"], "summary 2");

    let summarizer = read(
        machine,
        "session_data.read",
        json!({"section": "summarizer"}),
    )
    .await
    .unwrap();
    assert_eq!(summarizer["state"], "ready");
    for section in ["meta", "token_breakdown"] {
        assert_eq!(
            read(machine, "session_data.read", json!({"section": section})).await,
            Err("store_unavailable".into()),
            "{section} needs the session's first Setup"
        );
    }
}

#[tokio::test]
async fn app_reads_serve_an_installed_session_before_its_first_setup() {
    let (_sender, receiver) = installed().await;
    assert_served_from_store(&receiver).await;
}

#[tokio::test]
async fn app_reads_serve_an_installed_session_after_a_restart() {
    let (_sender, receiver) = installed().await;
    let receiver = receiver.restart().await;
    assert_served_from_store(&receiver).await;
}

#[tokio::test]
async fn app_reads_still_refuse_a_released_session_as_moved() {
    let (sender, _receiver) = installed().await;
    for (method, params) in [
        ("context.states", json!({"message_ids": ["m-a"]})),
        ("session_data.read", json!({"section": "meta"})),
    ] {
        assert_eq!(
            read(&sender, method, params).await,
            Err(SESSION_MOVED.into())
        );
    }
}

#[tokio::test]
async fn app_reads_still_refuse_a_session_no_store_holds() {
    let (_sender, receiver) = installed().await;
    for (method, params) in [
        ("context.states", json!({"message_ids": ["m-a"]})),
        ("session_data.read", json!({"section": "summarizer"})),
    ] {
        assert_eq!(
            read_session(&receiver, "never-here", method, params).await,
            Err("session_not_found".into()),
            "{method}"
        );
    }
}
