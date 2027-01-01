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

#[tokio::test]
async fn a_group_ends_at_the_recommended_texts_or_tokens() {
    let budget = |policy: Value| row_with("recommended_batch", policy);
    let long = |tokens: usize| "x".repeat(tokens * 4);
    for (row, texts, groups) in [
        (row(), texts(10), vec![8, 2]),
        // Four texts of 1,024 tokens: three are exactly the budget.
        (row(), vec![long(1024); 4], vec![3, 1]),
        // A text above the budget goes alone.
        (
            budget(json!({"rows": 8, "token_budget": 100})),
            vec![long(10), long(1000), long(10), long(10)],
            vec![1, 1, 2],
        ),
        // Without a number of tokens only the number of texts counts.
        (budget(json!({"rows": 3})), vec![long(1024); 4], vec![3, 1]),
        (budget(json!(4)), vec![long(2000); 5], vec![4, 1]),
    ] {
        let (fake, provider) = serving(row);
        let vectors = provider.embed_documents(&texts).await.unwrap();
        assert_eq!(group_sizes(&fake), groups);
        for (vector, text) in vectors.iter().zip(&texts) {
            assert_eq!(vector.as_ref().unwrap()[0], text.len() as f32);
        }
    }
}

/// Four groups of 119 seconds: far more than one group may take, and all of
/// them count.
#[tokio::test(start_paused = true)]
async fn each_group_on_a_processor_has_two_minutes_of_its_own() {
    let (fake, provider) = serving(row());
    *fake.batch_times.lock().unwrap() = seconds(&[119; 4]);
    let start = Instant::now();
    let vectors = provider.embed_documents(&texts(32)).await.unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(4 * 119));
    assert_eq!(made(&vectors), [true; 32]);
}

#[tokio::test(start_paused = true)]
async fn a_group_on_a_graphics_card_has_thirty_seconds() {
    for class in [json!("metal"), Value::Null] {
        let (fake, provider) = serving(row_with("device_class", class));
        *fake.batch_times.lock().unwrap() = seconds(&[29, 29, 31]);
        let start = Instant::now();
        let vectors = provider.embed_documents(&texts(24)).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(29 + 29 + 30));
        assert_eq!(
            made(&vectors),
            [[true; 16].as_slice(), &[false; 8]].concat()
        );
    }
}

/// The second of three groups takes too long, or fails. The first one's
/// vectors come back and the third isn't tried.
#[tokio::test(start_paused = true)]
async fn finished_groups_survive_the_group_that_ends_the_call() {
    for failure in [None, Some("engine_failed"), Some("backend_unavailable")] {
        let (fake, provider) = serving(row());
        match failure {
            Some(code) => *fake.refuse_at.lock().unwrap() = Some((2, code)),
            None => *fake.batch_times.lock().unwrap() = seconds(&[1, 121, 1]),
        }
        let vectors = provider.embed_documents(&texts(24)).await.unwrap();
        assert_eq!(
            made(&vectors),
            [[true; 8].as_slice(), &[false; 16]].concat()
        );
        assert_eq!(fake.params("embed.batch").len(), 2, "{failure:?}");
    }
}

/// When the first group is the one that fails there is nothing to return.
#[tokio::test(start_paused = true)]
async fn a_call_without_a_single_vector_fails() {
    let (fake, provider) = serving(row());
    *fake.batch_times.lock().unwrap() = seconds(&[121]);
    assert_eq!(
        provider.try_embed_documents(&texts(24)).await,
        Err(DocumentsFailure::Failed)
    );
    assert_eq!(fake.params("embed.batch").len(), 1);
}

/// A lane gives vectors of one length. Two lengths in one call mean that
/// something is wrong with the answers, and nobody knows with which, so the
/// good-looking group isn't used either.
#[tokio::test]
async fn groups_with_vectors_of_different_lengths_are_an_error() {
    let (fake, provider) = serving(row());
    let mut mixed = texts(8);
    mixed.push("wide".into());
    assert_eq!(
        provider.try_embed_documents(&mixed).await,
        Err(DocumentsFailure::Failed)
    );
    assert_eq!(group_sizes(&fake), [8, 1], "both groups were answered");
    // Each length on its own is fine.
    for texts in [&mixed[..8], &mixed[8..]] {
        let vectors = provider.try_embed_documents(texts).await.unwrap();
        assert!(vectors.iter().all(Option::is_some));
    }
}

#[tokio::test(start_paused = true)]
async fn no_group_starts_once_the_callers_time_is_over() {
    let (fake, provider) = serving(row());
    *fake.batch_times.lock().unwrap() = seconds(&[80; 4]);
    let start = Instant::now();
    let until = start + Duration::from_secs(90);
    let vectors = provider
        .embed_documents_until(&texts(32), until)
        .await
        .unwrap();
    // The second group began in time and was let finish.
    assert_eq!(start.elapsed(), Duration::from_secs(160));
    assert_eq!(
        made(&vectors),
        [[true; 16].as_slice(), &[false; 16]].concat()
    );
    // A caller whose time is already over still gets one group.
    let vectors = provider.embed_documents_until(&texts(16), until).await;
    assert_eq!(
        made(&vectors.unwrap()),
        [[true; 8].as_slice(), &[false; 8]].concat()
    );
}

/// Requests to an endpoint stop for five minutes after three failures. A
/// processor that needs its time isn't treated so: every call is made, and
/// searches go on.
#[tokio::test(start_paused = true)]
async fn a_slow_processor_is_asked_again_every_time() {
    let (fake, provider) = serving(row());
    *fake.batch_times.lock().unwrap() = seconds(&[121; 6]);
    for calls in 1..=6 {
        assert!(provider.embed_documents(&texts(1)).await.is_none());
        assert_eq!(fake.params("embed.batch").len(), calls);
    }
    assert!(provider.embed_search_query("where is it").await.is_some());
    assert!(provider.embed_documents(&texts(1)).await.is_some());
}

/// The most tokens the small model's tokenizer makes of `text`: a line break
/// is one, the text behind it and at the start gets a mark in front, and
/// digits are one each. With the start and end tokens.
fn worst_case(text: &str) -> usize {
    let marks = text.split('\n').filter(|line| !line.is_empty()).count();
    2 + marks + text.len()
}

fn too_long(text: &str) -> usize {
    if text.starts_with("too long") {
        9_000
    } else {
        text.len()
    }
}

fn add_memories(db: &ContextDb, contents: &[String]) {
    for content in contents {
        upkeep::test_support::add_memory(db, "pj", content, "active");
    }
}

/// The contents of the memories without a vector.
fn unembedded(db: &ContextDb) -> Vec<String> {
    db.with_connection(|conn| {
        conn.prepare(
            "SELECT content FROM memories WHERE id NOT IN (SELECT memory_id FROM memory_embeddings) ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    })
}

fn plan(provider: Provider) -> Plan {
    Plan {
        memory: true,
        embedding: Some(provider),
        git: None,
    }
}

/// Twelve thousand tokens in eight thousand bytes, if line breaks didn't
/// count when the text is cut.
#[tokio::test]
async fn a_memory_of_short_lines_of_digits_fits_the_small_model() {
    let digits = "1\n".repeat(5_000);
    for (id, bytes) in [(BEKKO, 5_450), ("gte-modernbert-base-metal", 8_176)] {
        let (_dir, db) = database();
        add_memories(&db, &[digits.clone(), "behind it".into()]);
        let (fake, provider) = serving(templated(id, Value::Null));
        if id == BEKKO {
            *fake.tokens.lock().unwrap() = Some(worst_case);
        }
        upkeep::run_project(&db, "pj", Path::new("."), &plan(provider), &|| 1).await;
        assert_eq!(unembedded(&db), [""; 0]);
        let text = fake.params("embed.batch")[0]["items"][0]["text"].clone();
        let text = text.as_str().unwrap();
        // As much of the text as the limit takes, and no more.
        assert_eq!(text.len(), bytes, "{id}");
        assert!(digits.starts_with(text));
    }
}

/// A text the engine won't take is the text's fault. The others of its group
/// get their vectors at once when the refusal names it. When it doesn't, the
/// texts go one at a time once nothing else of the page is left.
#[tokio::test]
async fn a_refused_memory_leaves_the_ones_behind_it_with_their_vectors() {
    for (nameless, rounds) in [(false, 1), (true, 2)] {
        let (_dir, db) = database();
        add_memories(&db, &["too long to embed".into()]);
        add_memories(&db, &texts(20));
        let (fake, provider) = serving(row());
        *fake.tokens.lock().unwrap() = Some(too_long);
        *fake.nameless.lock().unwrap() = nameless;
        for round in 1..=rounds {
            assert!(unembedded(&db).len() > 1, "before round {round}");
            upkeep::run_project(&db, "pj", Path::new("."), &plan(provider.clone()), &|| 1).await;
        }
        assert_eq!(
            unembedded(&db),
            ["too long to embed"],
            "nameless: {nameless}"
        );
        if !nameless {
            // Refused once, sent again without it, then the other groups.
            assert_eq!(group_sizes(&fake), [8, 7, 8, 5]);
        }
        assert!(provider.serving_model_id().is_some(), "the lane is fine");
    }
}

#[tokio::test]
async fn a_batch_of_refused_texts_is_a_refusal_and_not_a_failure() {
    let (fake, provider) = serving(row());
    *fake.tokens.lock().unwrap() = Some(too_long);
    let refused = vec!["too long a".to_owned(), "too long b".to_owned()];
    assert_eq!(
        provider.try_embed_documents(&refused).await,
        Err(DocumentsFailure::Refused)
    );
    // Another failure in the same call says more than the refusal.
    let mut later = texts(16);
    later[..8].fill("too long".into());
    *fake.nameless.lock().unwrap() = true;
    *fake.refuse_at.lock().unwrap() = Some((fake.params("embed.batch").len() + 2, "engine_failed"));
    assert_eq!(
        provider.try_embed_documents(&later).await,
        Err(DocumentsFailure::Failed)
    );
}

/// Stores a summary whose messages make many windows.
fn long_summary(db: &ContextDb, session: &str, sentences: usize) {
    upkeep::chunks::test_support::compartment(db, session, "What the long chat was about.");
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO message_history_fts(session_id, message_ordinal, message_id, role, content)
             VALUES (?1, 1, 'm1', 'user', ?2)",
            [session, &(0..sentences)
                    .map(|index| format!("Detail {index} of the store. "))
                    .collect::<String>()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map(session_id, message_ordinal, fts_rowid) VALUES (?1, 1, ?2)",
            rusqlite::params![session, conn.last_insert_rowid()],
        )
        .unwrap();
    });
}

/// Each round has time for one group of the summary's windows. What a round
/// made is kept, the next one goes on with the same summary, and no window is
/// sent twice.
#[tokio::test(start_paused = true)]
async fn a_long_summary_is_embedded_over_several_rounds_without_repeating_a_window() {
    let (_dir, db) = database();
    upkeep::chunks::test_support::compartment(&db, "older", "An older chat.");
    long_summary(&db, "long", 1_500);
    let (fake, provider) = serving(row());
    *fake.batch_times.lock().unwrap() = seconds(&[100; 40]);
    let owned = || {
        ["older", "long"]
            .map(|chat| ("opencode".into(), chat.into()))
            .to_vec()
    };
    let mut summaries = Vec::new();
    for _ in 0..10 {
        let start = Instant::now();
        let report = upkeep::run_project_scoped(
            &db,
            "pj",
            Path::new("."),
            &plan(provider.clone()),
            &|| 1,
            &owned,
        )
        .await;
        // One group past the 90 seconds a round has at most.
        assert!(start.elapsed() <= Duration::from_secs(90 + 120));
        summaries.push(report.chunk_summaries_embedded);
        if !report.chunk_backlog {
            break;
        }
        assert!(report.chunks_embedded > 0, "each round gets further");
    }
    assert!(summaries.len() > 2, "{summaries:?}");
    assert_eq!(summaries.iter().sum::<usize>(), 2, "{summaries:?}");
    let sent: Vec<String> = fake
        .params("embed.batch")
        .iter()
        .flat_map(|params| params["items"].as_array().unwrap().clone())
        .map(|item| item["text"].as_str().unwrap().to_owned())
        .collect();
    let distinct: std::collections::BTreeSet<_> = sent.iter().collect();
    assert_eq!(distinct.len(), sent.len(), "a window was sent twice");
    assert_eq!(sent.last().unwrap(), "History\nAn older chat.");
    let stored: i64 = db.with_connection(|conn| {
        conn.query_row(
            "SELECT count(*) FROM compartment_chunk_embeddings",
            [],
            |row| row.get(0),
        )
        .unwrap()
    });
    assert_eq!(stored, sent.len() as i64);
}

/// On battery, the history of old chats waits, and is done once the computer
/// is plugged in. Today's chats and memories don't wait.
#[tokio::test]
async fn old_history_waits_while_the_computer_runs_on_battery() {
    const DAY: i64 = 24 * 60 * 60 * 1000;
    let (_dir, db) = database();
    let old = upkeep::chunks::test_support::compartment(&db, "old", "An old chat.");
    let today = upkeep::chunks::test_support::compartment(&db, "today", "A chat from today.");
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE compartments SET created_at = ?1 WHERE id = ?2",
            rusqlite::params![9 * DAY + 1, today],
        )
        .unwrap()
    });
    add_memories(&db, &texts(1));
    let (fake, provider) = serving(row());
    *fake.on_battery.lock().unwrap() = true;
    let embedded = || -> Vec<i64> {
        db.with_connection(|conn| {
            conn.prepare(
                "SELECT DISTINCT compartment_id FROM compartment_chunk_embeddings ORDER BY 1",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
        })
    };
    let owned = || {
        ["old", "today"]
            .map(|session| ("opencode".to_owned(), session.to_owned()))
            .to_vec()
    };
    let round = || async {
        upkeep::run_project_scoped(
            &db,
            "pj",
            Path::new("."),
            &plan(provider.clone()),
            &|| 10 * DAY,
            &owned,
        )
        .await
    };
    for _ in 0..3 {
        round().await;
        assert_eq!(embedded(), [today]);
    }
    let marked: Vec<bool> = fake
        .params("embed.batch")
        .iter()
        .map(|params| params.get("can_wait").is_some())
        .collect();
    // The memory and today's chat once, and the old chat in every round.
    assert_eq!(marked.iter().filter(|marked| !**marked).count(), 2);
    assert_eq!(marked.iter().filter(|marked| **marked).count(), 3);
    *fake.on_battery.lock().unwrap() = false;
    round().await;
    assert_eq!(embedded(), [old, today]);
}

/// 5,000 memories on a slow processor: the round ends one group after its
/// minute, with everything saved that was made.
#[tokio::test(start_paused = true)]
async fn a_round_of_memories_ends_one_group_after_its_time() {
    let (_dir, db) = database();
    add_memories(&db, &texts(100));
    let (fake, provider) = serving(row());
    *fake.batch_times.lock().unwrap() = seconds(&[50; 20]);
    let start = Instant::now();
    let report = upkeep::run_project(&db, "pj", Path::new("."), &plan(provider), &|| 1).await;
    assert_eq!(start.elapsed(), Duration::from_secs(100));
    assert_eq!(report.memories_embedded, 16);
    assert!(
        report.memory_backlog,
        "the rest goes on after a short pause"
    );
}

/// The lease of a sweep lasts five minutes and is renewed between batches of
/// 16 commits. A batch that a slow processor would work on for longer stops
/// while the lease still holds.
#[tokio::test(start_paused = true)]
async fn a_batch_of_commits_ends_while_its_lease_holds() {
    let (dir, db) = database();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    git(&["init", "-q"]);
    for index in 0..16 {
        git(&[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            &format!("commit {index}"),
        ]);
    }
    let (fake, provider) = serving(row_with("recommended_batch", json!(1)));
    *fake.batch_times.lock().unwrap() = seconds(&[119; 16]);
    let start = Instant::now();
    let wall = crate::memory_writes::now_ms();
    let clock = || wall + start.elapsed().as_millis() as i64;
    let plan = Plan {
        git: Some(upkeep::GitIndexing {
            since_days: 30,
            max_commits: 100,
        }),
        ..plan(provider)
    };
    let report = upkeep::run_project(&db, "pj", &repo, &plan, &clock).await;
    assert!(
        matches!(
            report.sweep,
            Some(upkeep::Sweep::Indexed { embedded: 2, .. })
        ),
        "{report:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(5 * 60));
}

/// Search with no default lane listed, and give the lookup in the catalog a
/// chance to end.
async fn search_without_default(link: &Arc<Link>) {
    assert_eq!(
        linked(link).embed_search_query_traced("query").await,
        (None, "unavailable")
    );
    tokio::task::yield_now().await;
}

/// The model rows of the recorded catalog are changed as the case says; the
/// line that names the cause comes once, and nothing is asked again within a
/// minute.
#[tokio::test(start_paused = true)]
async fn a_missing_default_is_explained_from_what_this_computer_can_run() {
    let changed = |change: &dyn Fn(&mut Value)| {
        let mut catalog = catalog();
        change(&mut catalog["result"]["models"]);
        Some(catalog)
    };
    let missing = |models: &mut Value| models[0]["install_state"] = json!("not_installed");
    let download = "ck-mc: semantic search is off: the Synapse module has not downloaded the model, so search uses words only. Download the model with `ck synapse models download <model>` module=synapse model=bekko-embedding-a25m";
    let downloading = "ck-mc: semantic search is off: the Synapse module's default embedding model is being downloaded, so search uses words only until it is there module=synapse model=bekko-embedding-a25m";
    let nothing_runs = "ck-mc: semantic search is off: the Synapse module has no model that can run on this computer, so search uses words only. To embed without Synapse, set an HTTP endpoint in `embedding` (provider \"openai-compatible\") module=synapse";
    let no_default = "ck-mc: the Synapse module lists no default embedding model, so search uses words only module=synapse";
    for (case, details, line) in [
        ("not downloaded", changed(&missing), download),
        (
            "being downloaded",
            changed(&|models| {
                missing(models);
                models[0]["download_job_id"] = json!("job-1");
            }),
            downloading,
        ),
        (
            "nothing runs",
            changed(&|models| *models = json!([])),
            nothing_runs,
        ),
        (
            "listed, but none of its backends runs",
            changed(&|models| {
                for backend in models[0]["backends"].as_array_mut().unwrap() {
                    backend["runnable"] = json!(false);
                }
            }),
            nothing_runs,
        ),
        (
            "no default among them",
            changed(&|models| models[0]["default_for_task"] = json!(false)),
            no_default,
        ),
        // Nothing is left to download, so the line must not ask for it.
        ("downloaded, but not listed", Some(catalog()), no_default),
        // Synapse before 0.1.0-alpha.10 may refuse the question.
        ("no answer", None, no_default),
    ] {
        let output = crate::test_log::capture();
        let fake = Fake::serving(Vec::new());
        *fake.details.lock().unwrap() = details;
        let link = Link::over(Arc::clone(&fake));
        for _ in 0..3 {
            search_without_default(&link).await;
        }
        assert_eq!(
            fake.params("models.catalog"),
            [json!({"task": "embed", "runnable_here": true})],
            "{case}"
        );
        tokio::time::advance(RELIST_AFTER).await;
        search_without_default(&link).await;
        assert_eq!(fake.params("models.catalog").len(), 2, "{case}");
        let text = output.text();
        assert_eq!(output.count(line), 1, "{case}: {text}");
        assert_eq!(text.matches("ck-mc:").count(), 1, "{case}: {text}");
        if line == downloading {
            assert!(!text.contains("ck synapse"), "{text}");
        }
    }
}

/// Once the default is downloaded it is listed, and search uses it.
#[tokio::test(start_paused = true)]
async fn a_downloaded_default_is_used_within_a_minute() {
    let fake = Fake::serving(Vec::new());
    let mut details = catalog();
    details["result"]["models"][0]["download_job_id"] = json!("job-1");
    *fake.details.lock().unwrap() = Some(details);
    let link = Link::over(Arc::clone(&fake));
    search_without_default(&link).await;
    *fake.catalog.lock().unwrap() = Some(vec![row()]);
    tokio::time::advance(RELIST_AFTER).await;
    assert!(linked(&link).embed_search_query("query").await.is_some());
    assert_eq!(fake.params("embed.query")[0]["model"], BEKKO);
}
