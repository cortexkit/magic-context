//! What a computer without a graphics card needs from the provider: the
//! question in the form its small model was trained with, groups of texts that
//! each have time enough on a processor, and a word on the model that has to
//! be downloaded first. The rows and catalogs are the engine's own, recorded in
//! `testdata/synapse-no-graphics-card-v1`.

use super::*;
use crate::context_db::ContextDb;
use crate::embedding::DocumentsFailure;
use crate::upkeep::{self, chunks::test_support::database, Plan};

const TASK: &str = "Given a question about a software project, retrieve the saved memories and conversation history that answer it";
const BEKKO: &str = "bekko-embedding-a25m-cpu";

/// The recorded row of the lane that runs on the processor: at most 8 texts
/// or 3,072 tokens a group.
fn row() -> Value {
    const LIST: &str = include_str!("../../testdata/synapse-no-graphics-card-v1/models-list.json");
    serde_json::from_str::<Value>(LIST).unwrap()["response"]["result"]["models"][0].clone()
}

fn row_with(member: &str, value: Value) -> Value {
    let mut row = row();
    row[member] = value;
    row
}

fn catalog() -> Value {
    const CATALOG: &str =
        include_str!("../../testdata/synapse-no-graphics-card-v1/models-catalog.json");
    serde_json::from_str::<Value>(CATALOG).unwrap()["response"].clone()
}

fn serving(row: Value) -> (Arc<Fake>, Provider) {
    let fake = Fake::serving(vec![row]);
    let provider = linked(&Link::over(Arc::clone(&fake)));
    (fake, provider)
}

/// What `question` is sent as on the lane of `row`.
async fn sent(row: Value, question: &str) -> String {
    let (fake, provider) = serving(row);
    assert!(provider.embed_search_query(question).await.is_some());
    fake.params("embed.query")[0]["text"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// A default lane named `id`, with a template for questions.
fn templated(id: &str, template: Value) -> Value {
    let mut row = lane(id, true, 'a');
    row["default_for_task"] = json!("embed");
    row["query_template"] = template;
    row
}

fn seconds(times: &[u64]) -> VecDeque<Duration> {
    times
        .iter()
        .map(|time| Duration::from_secs(*time))
        .collect()
}

/// How many texts each `embed.batch` call carried.
fn group_sizes(fake: &Fake) -> Vec<usize> {
    fake.params("embed.batch")
        .iter()
        .map(|params| params["items"].as_array().unwrap().len())
        .collect()
}

fn texts(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("text {index}")).collect()
}

fn made(vectors: &[Option<Vec<f32>>]) -> Vec<bool> {
    vectors.iter().map(Option::is_some).collect()
}

#[tokio::test]
async fn a_question_follows_the_template_of_its_lane() {
    let qwen = json!("Instruct: {task}\nQuery:{text}");
    assert_eq!(
        sent(templated("qwen3-embedding-0.6b-metal", qwen), "where is it").await,
        format!("Instruct: {TASK}\nQuery:where is it")
    );
    // A template needs no task, and a question may look like a template.
    assert_eq!(
        sent(
            templated("new-model-cpu", json!("search: {text}")),
            "what is {task} or {text}"
        )
        .await,
        "search: what is {task} or {text}"
    );
}

#[tokio::test]
async fn without_a_template_only_qwen3_gets_the_instruction() {
    let old = format!("Instruct: {TASK}\nQuery: where is it");
    for (id, expected) in [
        ("qwen3-embedding-0.6b-metal", old.as_str()),
        ("qwen3-embedding-4b-cuda", old.as_str()),
        ("gte-modernbert-base-metal", "where is it"),
        (BEKKO, "where is it"),
    ] {
        assert_eq!(
            sent(templated(id, Value::Null), "where is it").await,
            expected,
            "{id}"
        );
    }
    assert_eq!(sent(row(), "where is it").await, "where is it");
}

#[tokio::test]
async fn a_template_without_a_place_for_the_question_is_logged_once_for_each_lane() {
    let output = crate::test_log::capture();
    let line = "ck-mc: the Synapse module's query_template for a lane has no place for the question; questions go to it without a template";
    let mut other = templated("other-model-cpu", json!(7));
    other["default_for_task"] = Value::Null;
    let fake = Fake::serving(vec![
        templated("qwen3-embedding-0.6b-ane", json!("Query: {question}")),
        other,
    ]);
    let link = Link::over(Arc::clone(&fake));
    for user in [json!({}), json!({"embedding": {"model": "other-model"}})] {
        for _ in 0..3 {
            let provider = resolve(user.clone(), json!({}))
                .unwrap()
                .with_synapse_link(&link);
            assert!(provider.embed_search_query("where is it").await.is_some());
        }
    }
    for params in fake.params("embed.query") {
        assert_eq!(params["text"], "where is it");
    }
    assert_eq!(output.count(line), 2, "{}", output.text());
}

#[tokio::test]
async fn a_long_question_is_cut_and_the_template_around_it_is_not() {
    let long = "é".repeat(10_000);
    let text = sent(
        row_with("query_template", json!("Q: {text}\nA: {task}")),
        &long,
    )
    .await;
    let question = text
        .strip_prefix("Q: ")
        .and_then(|text| text.strip_suffix(&format!("\nA: {TASK}")))
        .expect("the template is whole");
    assert!(question.chars().all(|char| char == 'é'));
    // The line break counts twice; two bytes of the last character may be left.
    let used = text.len() + 1;
    assert!((8192 - 17 - 1..=8192 - 17).contains(&used), "{used}");
}

#[tokio::test]
async fn a_template_changes_neither_the_vectors_identity_nor_a_stored_text() {
    let mut ids = Vec::new();
    for template in [Value::Null, json!("Instruct: {task}\nQuery:{text}")] {
        let (fake, provider) = serving(row_with("query_template", template));
        assert!(provider.prepare().await);
        ids.push((provider.model_id(), provider.chunk_model_id()));
        provider.embed_documents(&texts(1)).await.unwrap();
        assert_eq!(fake.params("embed.batch")[0]["items"][0]["text"], "text 0");
    }
    assert_eq!(ids[0], ids[1]);
}
