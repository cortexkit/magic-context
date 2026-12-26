//! Batch jobs read through `embed.result`, against the replies Synapse's
//! own handlers recorded (`testdata/synapse-embed-result-v1`). A reply not
//! in the samples is built from one, changing only what the comment beside
//! it names, and is marked as derived.

use super::*;

/// The fingerprint every sample names; the lane in these tests is pinned
/// with it, so the samples' pages pass the lane's check.
const FINGERPRINT: &str = "351efd477b8c0bc009dbfe21a01986d9ae624ccf6106dc9ff6b6471ab29f4f19";
const LANE: &str = "qwen3-embedding-0.6b-ane";
/// The texts of the samples' batch (`batch-job.json`).
const TEXTS: [&str; 3] = ["hello world", "hello", "world again"];
/// The samples name the batch's items `a`, `b` and `c`; ck-mc names them
/// by position.
const IDS: [(&str, &str); 3] = [("a", "item:0"), ("b", "item:1"), ("c", "item:2")];

#[test]
fn the_samples_match_their_checksums() {
    let sums = std::fs::read_to_string(format!("{SAMPLES}/SHA256SUMS")).unwrap();
    let mut listed = Vec::new();
    for line in sums.lines() {
        let (digest, name) = line.split_once("  ").unwrap();
        let bytes = std::fs::read(format!("{SAMPLES}/{name}")).unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(&bytes)), digest, "{name}");
        listed.push(name.to_owned());
    }
    assert_eq!(listed.len(), 14);
    let mut present: Vec<String> = std::fs::read_dir(SAMPLES)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "README.md" && name != "SHA256SUMS")
        .collect();
    present.sort();
    listed.sort();
    assert_eq!(present, listed);
}

/// Sample `name`'s response as the runner client hands it over: the reply,
/// or a channel error's code as a refusal. Item ids are ck-mc's.
fn reply(name: &str) -> Result<Value, Refusal> {
    respond(sample(name)["response"].clone())
}

fn respond(mut response: Value) -> Result<Value, Refusal> {
    if let Some(code) = response.get("code") {
        return Err(Refusal::new(code.as_str().unwrap()));
    }
    if let Some(rows) = response["result"]["vectors"].as_array_mut() {
        for row in rows {
            let (_, id) = IDS.iter().find(|(from, _)| row["id"] == *from).unwrap();
            row["id"] = json!(id);
        }
    }
    Ok(response)
}

/// The params ck-mc sends where the sample `name` was recorded: the job and
/// the page of the recording, and `release`, which the recordings predate.
fn request(name: &str) -> Value {
    let mut params = sample(name)["request"]["params"].clone();
    params["release"] = json!(true);
    params
}

fn asked(job: &str, page: u64) -> Value {
    json!({"job_id": job, "page": page, "release": true})
}

/// The vector of sample item `index` (`a`, `b`, `c`), from its done page.
fn vector_of(index: usize) -> Vec<f32> {
    sample(&format!("done-page-{index}"))["response"]["result"]["vectors"][0]["vector"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_f64().unwrap() as f32)
        .collect()
}

/// Derived: a status of job `job` from `running.json`, with its `state` and
/// `pages_available` replaced.
fn status(job: &str, state: &str, available: u64) -> Result<Value, Refusal> {
    let mut response = sample("running")["response"].clone();
    response["result"]["job_id"] = json!(job);
    response["result"]["state"] = json!(state);
    response["result"]["pages_available"] = json!(available);
    respond(response)
}

/// Derived: page `index` of job `job` while it still runs, from
/// `done-page-<index>.json` with `state` `running` and the page counts as
/// they stand once that page is committed.
fn running_page(job: &str, index: u64) -> Result<Value, Refusal> {
    let mut response = sample(&format!("done-page-{index}"))["response"].clone();
    let result = &mut response["result"];
    result["job_id"] = json!(job);
    result["state"] = json!("running");
    result["page_count"] = json!(index + 1);
    result["pages_available"] = json!(index + 1);
    respond(response)
}

/// A provider on a lane pinned with the samples' fingerprint, whose
/// `embed.batch` takes the batch as job `job` and whose `embed.result`
/// answers `script` in order.
fn scripted(job: &str, script: Vec<Result<Value, Refusal>>) -> (Arc<Fake>, Arc<Link>) {
    scripted_on(FINGERPRINT, job, script)
}

/// [`scripted`] on a lane pinned with `fingerprint`.
fn scripted_on(
    fingerprint: &str,
    job: &str,
    script: Vec<Result<Value, Refusal>>,
) -> (Arc<Fake>, Arc<Link>) {
    let mut row = lane(LANE, true, 'a');
    row["fingerprints"] = json!([fingerprint]);
    row["default_for_task"] = json!("embed");
    let fake = Fake::serving(vec![row]);
    *fake.job.lock().unwrap() = Some(job_reply(job));
    *fake.results.lock().unwrap() = script.into();
    let link = Link::over(Arc::clone(&fake));
    (fake, link)
}

fn texts() -> Vec<String> {
    TEXTS.iter().map(|text| (*text).to_owned()).collect()
}

/// Milliseconds from `start` to each `embed.result` call.
fn offsets(fake: &Fake, start: Instant) -> Vec<u128> {
    fake.times("embed.result")
        .iter()
        .map(|at| at.duration_since(start).as_millis())
        .collect()
}

/// The lane `link` serves now, as a provider resolved afresh sees it.
fn serving(link: &Arc<Link>) -> Option<String> {
    linked(link).serving_model_id()
}

#[tokio::test(start_paused = true)]
async fn a_job_is_waited_for_and_read_page_by_page() {
    let job = "job-paged-sample";
    let (fake, link) = scripted(
        job,
        vec![
            reply("queued"),
            reply("running"),
            reply("running-page-0"),
            // Derived: page 1 is not committed yet after page 0 was.
            status(job, "running", 1),
            reply("done-page-1"),
            reply("done-page-2"),
        ],
    );
    let output = crate::test_log::capture();
    let start = Instant::now();
    let vectors = linked(&link).embed_documents(&texts()).await;
    assert_eq!(
        vectors,
        Some((0..3).map(|index| Some(vector_of(index))).collect())
    );
    assert_eq!(
        fake.params("embed.result"),
        [
            request("queued"),
            request("running"),
            request("running-page-0"),
            asked(job, 1),
            request("done-page-1"),
            request("done-page-2"),
        ]
    );
    // Each status is waited out, 250 ms first and twice as long each time
    // after; a committed page is followed at once by the next.
    assert_eq!(offsets(&fake, start), [0, 250, 750, 750, 1750, 1750]);
    assert_eq!(output.count("WARN"), 0, "{}", output.text());
}

#[tokio::test(start_paused = true)]
async fn a_done_job_is_read_straight_through() {
    let (fake, link) = scripted(
        "job-paged-sample",
        vec![
            reply("done-page-0"),
            reply("done-page-1"),
            reply("done-page-2"),
        ],
    );
    let start = Instant::now();
    let vectors = linked(&link).embed_documents(&texts()).await;
    assert_eq!(
        vectors,
        Some((0..3).map(|index| Some(vector_of(index))).collect())
    );
    // Not the cursor, request key or lane constraints that Synapse ignores
    // (`ignored-params.json`): only the job, the page
    // and `release`.
    assert_eq!(
        fake.params("embed.result"),
        [
            request("done-page-0"),
            request("done-page-1"),
            request("done-page-2"),
        ]
    );
    assert_eq!(offsets(&fake, start), [0, 0, 0]);
}

#[tokio::test(start_paused = true)]
async fn a_row_id_seen_twice_is_taken_once() {
    let job = "job-paged-sample";
    // Derived: page 1 carries item `a` again, with `c`'s vector.
    let mut again = sample("done-page-1")["response"].clone();
    let mut repeated = sample("done-page-2")["response"]["result"]["vectors"][0].clone();
    repeated["id"] = json!("a");
    again["result"]["vectors"]
        .as_array_mut()
        .unwrap()
        .push(repeated);
    let (_, link) = scripted(
        job,
        vec![reply("done-page-0"), respond(again), reply("done-page-2")],
    );
    let vectors = linked(&link).embed_documents(&texts()).await;
    assert_eq!(
        vectors,
        Some((0..3).map(|index| Some(vector_of(index))).collect())
    );
}

/// A job that never finishes is read until the caller's deadline, or five
/// minutes from its first read when the caller allows longer; the rows read
/// by then are kept, and nothing counts as failed.
#[tokio::test(start_paused = true)]
async fn a_job_that_keeps_running_is_read_until_the_limit() {
    let job = "job-paged-sample";
    // The provider's own 30 seconds, then a caller that would wait 10
    // minutes.
    for (fetch, limit) in [
        (None, Duration::from_secs(30)),
        (Some(Duration::from_secs(600)), Duration::from_secs(300)),
    ] {
        let mut script = vec![reply("running-page-0")];
        // Derived: page 1 is never committed.
        script.extend((0..200).map(|_| status(job, "running", 1)));
        let (fake, link) = scripted(job, script);
        let mut provider = linked(&link);
        if let Some(fetch) = fetch {
            provider = provider.with_timeouts_for_test(fetch, Duration::from_secs(5));
        }
        let output = crate::test_log::capture();
        let start = Instant::now();
        let vectors = provider.embed_documents(&texts()).await;
        assert_eq!(start.elapsed(), limit);
        assert_eq!(vectors, Some(vec![Some(vector_of(0)), None, None]));
        let mut expected = vec![0, 0, 250, 750, 1750];
        while expected.last().unwrap() + 2000 < limit.as_millis() {
            expected.push(expected.last().unwrap() + 2000);
        }
        assert_eq!(offsets(&fake, start), expected);
        let params = fake.params("embed.result");
        assert_eq!(params[0], asked(job, 0));
        assert!(params[1..].iter().all(|params| *params == asked(job, 1)));
        assert_eq!(
            output.count("ck-mc: stopped reading a Synapse embedding job at its time limit; its items without a vector are embedded on a later run job_id=job-paged-sample state=running pages_read=1"),
            1,
            "{}",
            output.text()
        );
        assert_eq!(output.count("WARN"), 0, "{}", output.text());
        assert_eq!(serving(&link), Some(identity(LANE, FINGERPRINT)));
    }
}

/// What `embed.batch` refused with `code` leaves: the request's outcome and
/// the lane served afterwards.
async fn after_batch_refusal(code: &str) -> (Option<Vec<Option<Vec<f32>>>>, Option<String>) {
    let (fake, link) = scripted("unused", Vec::new());
    fake.refuse("embed.batch", Refusal::new(code));
    let vectors = linked(&link).embed_documents(&texts()).await;
    (vectors, serving(&link))
}

#[tokio::test(start_paused = true)]
async fn a_job_that_fails_is_classified_as_the_same_batch_refusal() {
    // The job's run outlived its time in Synapse before any page was
    // committed: as `embed.batch` refused with `deadline_exceeded`, the
    // request fails and the lane stays in use.
    let job = "job-deadline-sample";
    let (fake, link) = scripted(job, vec![reply("failed-transient-deadline")]);
    let output = crate::test_log::capture();
    let vectors = linked(&link).embed_documents(&texts()).await;
    assert_eq!(
        fake.params("embed.result"),
        [request("failed-transient-deadline")]
    );
    let outcome = (vectors, serving(&link));
    assert_eq!(outcome, (None, Some(identity(LANE, FINGERPRINT))));
    assert_eq!(outcome, after_batch_refusal("deadline_exceeded").await);
    assert_eq!(
        output.count("ck-mc: a Synapse method for embeddings failed; that request falls back to words only method=embed.result code=deadline_exceeded"),
        1,
        "{}",
        output.text()
    );
}

#[tokio::test(start_paused = true)]
async fn a_job_that_fails_after_pages_were_read_keeps_their_rows() {
    let job = "job-permanent-sample";
    let (fake, link) = scripted(
        job,
        vec![
            running_page(job, 0),
            running_page(job, 1),
            reply("failed-permanent"),
        ],
    );
    let output = crate::test_log::capture();
    let vectors = linked(&link).embed_documents(&texts()).await;
    assert_eq!(
        vectors,
        Some(vec![Some(vector_of(0)), Some(vector_of(1)), None])
    );
    assert_eq!(
        fake.params("embed.result"),
        [asked(job, 0), asked(job, 1), asked(job, 2)]
    );
    // `idempotency_conflict` leaves the lane in use, as it does when
    // `embed.batch` refuses with it.
    assert_eq!(serving(&link), Some(identity(LANE, FINGERPRINT)));
    assert_eq!(
        after_batch_refusal("idempotency_conflict").await,
        (None, Some(identity(LANE, FINGERPRINT)))
    );
    assert_eq!(
        output.count("ck-mc: a Synapse method for embeddings failed; that request falls back to words only method=embed.result code=idempotency_conflict"),
        1,
        "{}",
        output.text()
    );
}

/// A job or page Synapse doesn't know ends that job alone: what was read
/// is kept, one line says so, and the lane stays in use.
#[tokio::test(start_paused = true)]
async fn a_job_synapse_no_longer_knows_ends_only_that_job() {
    let paged = "job-paged-sample";
    let cases = [
        ("unknown-job", "job-never-issued", Vec::new(), 0),
        ("expired-job", "job-deadline-sample", Vec::new(), 0),
        // The job finished right after its third page while the client
        // read it as running, so it asks for a fourth.
        (
            "page-out-of-range",
            paged,
            vec![
                running_page(paged, 0),
                running_page(paged, 1),
                running_page(paged, 2),
            ],
            3,
        ),
    ];
    for (name, job, mut script, read) in cases {
        script.push(reply(name));
        let (fake, link) = scripted(job, script);
        let output = crate::test_log::capture();
        let vectors = linked(&link).embed_documents(&texts()).await;
        let expected: Vec<Option<Vec<f32>>> = (0..3)
            .map(|index| (index < read).then(|| vector_of(index)))
            .collect();
        assert_eq!(vectors, Some(expected), "{name}");
        let params = fake.params("embed.result");
        assert_eq!(params.last(), Some(&request(name)), "{name}");
        assert_eq!(
            params,
            (0..=read as u64)
                .map(|page| asked(job, page))
                .collect::<Vec<_>>(),
            "{name}"
        );
        assert_eq!(
            output.count(&format!("ck-mc: a Synapse embedding job has no more results to read (invalid_request); its items without a vector are embedded on a later run job_id={job} page={read}")),
            1,
            "{name}: {}",
            output.text()
        );
        assert_eq!(output.count("WARN"), 0, "{name}: {}", output.text());
        assert_eq!(serving(&link), Some(identity(LANE, FINGERPRINT)), "{name}");
    }
}

/// A reply that is neither a page nor a status of a known state is an
/// unusable answer, as any malformed reply is: the request gets nothing.
#[tokio::test(start_paused = true)]
async fn a_reply_that_is_neither_a_page_nor_a_status_is_unusable() {
    let job = "job-paged-sample";
    // Derived: page 1 answering a request for page 0.
    let mut misplaced = sample("done-page-0")["response"].clone();
    misplaced["result"]["page"] = json!(1);
    // Derived: page 0 of another job.
    let mut other = sample("done-page-0")["response"].clone();
    other["result"]["job_id"] = json!("job-other");
    let cases = [
        ("an unknown state", vec![status(job, "paused", 0)]),
        ("a done job's status", vec![status(job, "done", 3)]),
        ("another job's page", vec![respond(other)]),
        ("another page", vec![respond(misplaced)]),
    ];
    for (case, script) in cases {
        let (_, link) = scripted(job, script);
        let vectors = linked(&link).embed_documents(&texts()).await;
        assert_eq!(vectors, None, "{case}");
        assert_eq!(serving(&link), Some(identity(LANE, FINGERPRINT)), "{case}");
    }
}

/// The same exchanges from a later engine. It writes the vectors' numbers
/// shorter, and refuses a reused request key at `embed.batch`.
const LATER_SAMPLES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/testdata/synapse-embed-result-v1-20261226"
);

fn later_sample(name: &str) -> Value {
    let path = format!("{LATER_SAMPLES}/{name}.json");
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// The fingerprint the later engine's pages name.
fn later_fingerprint() -> String {
    later_sample("done-page-0")["response"]["result"]["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test(start_paused = true)]
async fn a_later_engines_shorter_numbers_are_the_same_vectors_bit_for_bit() {
    let fingerprint = later_fingerprint();
    assert_ne!(fingerprint, FINGERPRINT);
    let script = ["queued", "running-page-0", "done-page-1", "done-page-2"]
        .map(|name| respond(later_sample(name)["response"].clone()));
    let (_, link) = scripted_on(&fingerprint, "job-paged-sample", script.into());
    let vectors = linked(&link).embed_documents(&texts()).await.unwrap();
    for (index, vector) in vectors.iter().enumerate() {
        let bits = |vector: &[f32]| vector.iter().map(|n| n.to_bits()).collect::<Vec<_>>();
        assert_eq!(
            bits(vector.as_ref().unwrap()),
            bits(&vector_of(index)),
            "{index}"
        );
    }
}

/// The refusals the later engine words or places differently end the batch
/// without a vector, are not asked again, and leave the lane serving.
#[tokio::test(start_paused = true)]
async fn a_later_engines_refusals_end_the_batch_and_leave_the_lane_serving() {
    let fingerprint = later_fingerprint();
    let conflict = later_sample("batch-key-conflict")["response"].clone();
    let failed = respond(later_sample("failed-permanent")["response"].clone());
    for (name, batch, script) in [
        ("batch-key-conflict", conflict, vec![]),
        (
            "failed-permanent",
            job_reply("job-permanent-sample"),
            vec![failed],
        ),
    ] {
        let (fake, link) = scripted_on(&fingerprint, "job-permanent-sample", script);
        *fake.job.lock().unwrap() = Some(batch);
        assert_eq!(
            linked(&link).embed_documents(&texts()).await,
            None,
            "{name}"
        );
        assert_eq!(fake.times("embed.batch").len(), 1, "{name}");
        assert_eq!(serving(&link), Some(identity(LANE, &fingerprint)), "{name}");
    }
}

/// The pages can all be read before the job counts as done. The later engine
/// then answers the page after the last with the job's status.
#[tokio::test(start_paused = true)]
async fn a_status_right_after_the_last_page_ends_the_job_and_keeps_its_rows() {
    let fingerprint = later_fingerprint();
    let job = "job-paged-sample";
    let later_page = |index: u64| {
        let mut response = later_sample(&format!("done-page-{index}"))["response"].clone();
        let result = &mut response["result"];
        result["state"] = json!("running");
        result["page_count"] = json!(index + 1);
        result["pages_available"] = json!(index + 1);
        respond(response)
    };
    let after_last = later_sample("page-after-last")["response"].clone();
    // Derived: a job that ends with more pages than were read.
    let mut longer = after_last.clone();
    longer["result"]["page_count"] = json!(4);
    // Derived: a job that ends without a page.
    let mut empty = after_last.clone();
    empty["result"]["page_count"] = json!(0);
    empty["result"]["pages_available"] = json!(0);
    let rows = (0..3).map(|index| Some(vector_of(index))).collect();
    for (pages, end, expected) in [
        (3, after_last, Some(rows)),
        (3, longer, None),
        (0, empty, None),
    ] {
        let mut script: Vec<_> = (0..pages).map(later_page).collect();
        script.push(respond(end));
        let (fake, link) = scripted_on(&fingerprint, job, script);
        assert_eq!(linked(&link).embed_documents(&texts()).await, expected);
        assert_eq!(fake.params("embed.result").last(), Some(&asked(job, pages)));
    }
}
