use std::collections::BTreeMap;
use std::time::Duration;

use subc_client_rs::CatalogEntry;
use subc_control::CatalogState;

use super::*;
use crate::dreamer::run::tests::Client;

const RESTARTING: &str = include_str!(concat!(
    env!("MC_MODULE_MANIFEST_DIR"),
    "/testdata/catalog-state-v1/catalog-list.accepting.reply.json"
));
const REPLACED: &str = include_str!(concat!(
    env!("MC_MODULE_MANIFEST_DIR"),
    "/testdata/catalog-state-v1/catalog-list.replaced.reply.json"
));
const NO_READER: &str = "no code-reading tools: no module provides tool-provider/v1";

fn sample(wire: &str) -> CatalogEntry {
    let response: Value = serde_json::from_str(wire).unwrap();
    let mut entry: CatalogEntry = serde_json::from_value(response["modules"][0].clone()).unwrap();
    // The sample tool provider claims a fixture capability, not the routing
    // capability ck-mc requires. The wire fixture stays unchanged.
    entry.capabilities.as_mut().unwrap().provides =
        vec![cortexkit_role_tool_provider::PROVIDES.into()];
    entry
}

fn replacement() -> CatalogEntry {
    let mut entry = sample(REPLACED);
    // The daemon sample is nonce-less; a routeable replacement must be verified.
    entry.nonce_verified = true;
    entry
}

fn client(snapshots: impl IntoIterator<Item = Vec<CatalogEntry>>) -> Client {
    let mut client = Client::new(&[], &[]);
    client.providers.clear();
    client.catalog = Ok(vec![("read", &[CODE_READ])]);
    *client.provider_snapshots.get_mut().unwrap() = snapshots.into_iter().collect();
    client
}

fn assert_reads(client: &Client, start: Instant, seconds: impl IntoIterator<Item = u64>) {
    assert_eq!(
        *client.provider_snapshot_reads.lock().unwrap(),
        seconds
            .into_iter()
            .map(|s| start + Duration::from_secs(s))
            .collect::<Vec<_>>(),
    );
}

#[tokio::test(start_paused = true)]
async fn a_reader_that_restarts_is_selected_when_it_returns() {
    let start = Instant::now();
    let client = client([
        vec![sample(RESTARTING)],
        vec![sample(RESTARTING)],
        vec![replacement()],
    ]);
    assert_eq!(
        select_reader(&client, "/work").await,
        Ok(Reader::open("sample-reader"))
    );
    assert_reads(&client, start, [0, 2, 4]);
    assert_eq!(
        *client.asked.lock().unwrap(),
        [
            ("sample-reader".into(), None),
            ("sample-reader".into(), Some("reader".into())),
        ],
        "no route was opened to the unready reader",
    );
}

#[tokio::test(start_paused = true)]
async fn a_starting_alternative_can_win_before_the_original_provider_returns() {
    let start = Instant::now();
    let mut alternative = sample(RESTARTING);
    alternative.module_id = "other-reader".into();
    alternative.state = Some(CatalogState::Starting);
    let mut ready = replacement();
    ready.module_id.clone_from(&alternative.module_id);
    let mut client = client([
        vec![sample(RESTARTING), alternative],
        vec![sample(RESTARTING), ready],
    ]);
    client.providers.push("not-a-reader");
    client.no_reader_preset.push("not-a-reader");
    assert_eq!(
        select_reader(&client, "/work").await,
        Ok(Reader::open("other-reader"))
    );
    assert_reads(&client, start, [0, 2]);
}

#[tokio::test(start_paused = true)]
async fn a_ready_reader_needs_no_lifecycle_check() {
    let start = Instant::now();
    let mut client = client([vec![sample(RESTARTING)]]);
    client.providers.push("ready-reader");
    assert_eq!(
        select_reader(&client, "/work").await,
        Ok(Reader::open("ready-reader"))
    );
    assert_reads(&client, start, []);
    assert_eq!(Instant::now(), start);
}

#[tokio::test(start_paused = true)]
async fn a_reader_still_restarting_at_the_cap_times_out() {
    let start = Instant::now();
    let client = client([vec![sample(RESTARTING)]]);
    assert_eq!(
        select_reader(&client, "/work").await.unwrap_err(),
        format!("{NO_READER} after waiting 120 s for sample-reader to finish restarting"),
    );
    assert_eq!(start.elapsed(), Duration::from_secs(120));
    assert_reads(&client, start, (0..120).step_by(2));
}

#[tokio::test(start_paused = true)]
async fn a_reader_wait_cannot_outlast_the_task_deadline() {
    let start = Instant::now();
    let client = client([vec![sample(RESTARTING)]]);
    let deadline = start + Duration::from_secs(5);
    assert_eq!(
        select_reader_before(&client, "/work", Some(deadline))
            .await
            .unwrap_err(),
        format!("{NO_READER} after waiting 5 s for sample-reader to finish restarting"),
    );
    assert_eq!(Instant::now(), deadline);
    assert_reads(&client, start, [0, 2, 4]);
}

#[tokio::test(start_paused = true)]
async fn a_stopped_failed_or_disappeared_reader_ends_the_wait() {
    for terminal in [
        Some(CatalogState::Stopped),
        Some(CatalogState::Failed),
        None,
    ] {
        let start = Instant::now();
        let client = client([
            vec![sample(RESTARTING)],
            terminal
                .map(|state| {
                    let mut entry = sample(RESTARTING);
                    entry.state = Some(state);
                    entry
                })
                .into_iter()
                .collect(),
        ]);
        assert_eq!(
            select_reader(&client, "/work").await.unwrap_err(),
            format!("{NO_READER} after waiting 2 s for sample-reader to finish restarting"),
        );
        assert_reads(&client, start, [0, 2]);
    }
}

#[tokio::test(start_paused = true)]
async fn no_provider_listed_fails_without_waiting() {
    let start = Instant::now();
    let client = client([vec![]]);
    assert_eq!(
        select_reader(&client, "/work").await.unwrap_err(),
        NO_READER
    );
    assert_reads(&client, start, [0]);
    assert_eq!(Instant::now(), start);
}

#[tokio::test(start_paused = true)]
async fn a_running_reader_still_needs_nonce_verification() {
    let client = client([vec![sample(RESTARTING)], vec![sample(REPLACED)]]);
    assert_eq!(
        select_reader(&client, "/work").await.unwrap_err(),
        format!("{NO_READER} after waiting 2 s for sample-reader to finish restarting"),
    );
    assert!(client.asked.lock().unwrap().is_empty());
}

fn lab_child() -> Child {
    Child {
        session: SessionRef::new("runner", "lab", "session"),
        payer: crate::client::Payer::Unnamed,
        project_root: Some("/work".into()),
    }
}

#[tokio::test(start_paused = true)]
async fn sidekick_waits_for_prefrontal_and_then_fetches_its_preset() {
    let start = Instant::now();
    let mut restarting = sample(RESTARTING);
    restarting.module_id = SIDEKICK_PROVIDER.into();
    let mut ready = replacement();
    ready.module_id = SIDEKICK_PROVIDER.into();
    let mut client = client([vec![restarting], vec![ready]]);
    let mut listing = CatalogAnswer::default();
    listing.presets = vec![SIDEKICK_PRESET.into()];
    let mut catalog = CatalogAnswer::default();
    let mut tool = cortexkit_role_tool_provider::catalog::CatalogTool::default();
    tool.name = SIDEKICK_NAME.into();
    catalog.tools = vec![tool];
    client.lab_catalogs = Some(BTreeMap::from([
        ((SIDEKICK_PROVIDER, None), Ok(listing)),
        ((SIDEKICK_PROVIDER, Some(SIDEKICK_PRESET)), Ok(catalog)),
    ]));
    let sidekick = sidekick_tool(&client, &lab_child(), None, start + Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(sidekick.tool.name, SIDEKICK_NAME);
    assert_reads(&client, start, [0, 2]);
    assert_eq!(client.asked.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn sidekick_does_not_wait_for_an_unrelated_tool_provider() {
    let start = Instant::now();
    let client = client([vec![sample(RESTARTING)]]);
    let error = sidekick_tool(&client, &lab_child(), None, start + Duration::from_secs(30))
        .await
        .err()
        .unwrap();
    assert_eq!(
        error,
        "sidekick unavailable from prefrontal: not installed or not ready as a tool provider"
    );
    assert_reads(&client, start, [0]);
    assert_eq!(Instant::now(), start);
}
