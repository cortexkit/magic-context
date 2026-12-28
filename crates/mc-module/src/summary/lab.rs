//! Owner-only experiments using a fixed model route on transcripts the module holds.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use cortexkit_role_routing::report::Outcome;
use serde::Deserialize;

pub(crate) use super::lab_store::Case;
use super::{lab_store, *};
use crate::client::{Child, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::{self, Router};
use crate::summary::account_wait::SendKind;
use crate::summary::prompts::SummaryPrompts;
use crate::summary::two_pass::turn_one;
use crate::summary::two_pass::turn_two;
use crate::summary::validate::validate_historian_output_for_run;
use crate::summary::{chunk, fit};
use cortexkit_role_compaction::read::{SessionRef, StepUsage};
use serde_json::{json, Value};
use std::time::Duration;

const BENCH: &str = "mc-ladder-bench";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
#[path = "lab_tests.rs"]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Spec {
    route: String,
    pub(crate) out_dir: PathBuf,
    cases: Option<Vec<Case>>,
    #[serde(default = "default_cases")]
    max_cases: usize,
    #[serde(default = "default_per_session")]
    per_session: usize,
}

fn default_cases() -> usize {
    30
}
fn default_per_session() -> usize {
    3
}

impl Spec {
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
        if !path.is_absolute() || !path.metadata().is_ok_and(|meta| meta.is_file()) {
            return Err("spec must name an absolute path to a regular file".into());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(65537).read_to_end(&mut bytes))
            .map_err(|error| error.to_string())?;
        if bytes.len() > 65536 {
            return Err("spec exceeds 64 KiB".into());
        }
        let mut spec: Self = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if spec
            .route
            .split_once('/')
            .is_none_or(|(provider, model)| provider.is_empty() || model.is_empty())
            || spec.route.chars().any(char::is_whitespace)
            || spec.max_cases == 0
            || spec.per_session == 0
            || spec.cases.as_ref().is_some_and(|cases| {
                cases.len() > spec.max_cases
                    || cases.iter().any(|case| {
                        case.session.is_empty()
                            || case.harness.is_empty()
                            || case.from >= case.until
                            || case.until > i64::MAX as u64
                    })
            })
        {
            return Err("invalid route, case range, or case count".into());
        }
        let out = &spec.out_dir;
        if !out.is_absolute()
            || out
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err("out_dir must be absolute and must not contain `..`".into());
        }
        let name = out.file_name().ok_or("out_dir must name a new directory")?;
        let parent = out
            .parent()
            .expect("absolute path with file name")
            .canonicalize()
            .map_err(|error| error.to_string())?;
        spec.out_dir = parent.join(name);
        for root in [
            cortexkit_paths::cortexkit_data_dir(),
            cortexkit_paths::cortexkit_config_dir(),
        ]
        .into_iter()
        .flatten()
        {
            let root = root.canonicalize().unwrap_or(root);
            if spec.out_dir.starts_with(root) {
                return Err("out_dir is inside live CortexKit data or configuration".into());
            }
        }
        make_dir(&spec.out_dir)?;
        Ok(spec)
    }
}

fn make_dir(path: &Path) -> Result<(), String> {
    // Only Unix sets a mode on the builder, so elsewhere it is never mutated.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(path)
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn artifact(path: &Path, file: &str, value: &Value) -> Result<(), String> {
    let path = path.join(file);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::to_writer_pretty(&mut file, value).map_err(|error| error.to_string())?;
    file.write_all(b"\n").map_err(|error| error.to_string())
}

pub(crate) struct SessionInput {
    pub(crate) request: Request,
    pub(crate) authority: Option<crate::memory_levels::Authority>,
    pub(crate) embedding: Option<crate::embedding::Provider>,
}

pub(crate) async fn execute<C: RunnerClient + Router + 'static>(
    client: &C,
    module: &crate::module::Module<C>,
    source: &Path,
    spec: Spec,
) {
    let result = execute_cases(client, source, &spec, |case| async move {
        module.summary_lab_session(&case).await
    })
    .await;
    let manifest = result.unwrap_or_else(|error| json!({"outcome":"error", "reason":error}));
    let _ = artifact(&spec.out_dir, "manifest.json", &manifest);
}

async fn execute_cases<
    C: RunnerClient + Router,
    F: std::future::Future<Output = Result<SessionInput, String>>,
>(
    client: &C,
    source: &Path,
    spec: &Spec,
    mut session: impl FnMut(Case) -> F,
) -> Result<Value, String> {
    let cases = match &spec.cases {
        Some(cases) => cases.clone(),
        None => lab_store::cases(&lab_store::open(source)?, spec.max_cases, spec.per_session)
            .map_err(|error| error.to_string())?,
    };
    let mut listed = Vec::new();
    let mut stopped = None;
    for (index, case) in cases.iter().enumerate() {
        let name = format!("bench-{index:02}");
        let status = if let Some(reason) = &stopped {
            json!({"outcome":"skipped", "reason":reason})
        } else {
            let dir = spec.out_dir.join(&name);
            make_dir(&dir)?;
            match session(case.clone()).await {
                Ok(input) => match run_case(client, source, &dir, &spec.route, case, input).await {
                    Ok(status) => status,
                    Err(reason) => json!({"outcome":"failed", "reason":reason}),
                },
                Err(reason) => json!({"outcome":"skipped", "reason":reason}),
            }
        };
        if status["outcome"] == "stopped" {
            stopped = status["reason"].as_str().map(str::to_owned);
        }
        listed.push(json!({"case":name,"range":case,"status":status}));
    }
    Ok(
        json!({"route":spec.route, "outcome":if stopped.is_some() {"stopped"} else {"complete"},"cases":listed}),
    )
}

async fn run_case<C: RunnerClient + Router>(
    client: &C,
    source: &Path,
    dir: &Path,
    pin: &str,
    case: &Case,
    mut input: SessionInput,
) -> Result<Value, String> {
    let rows = {
        let conn = lab_store::open(source)?;
        let recorded = lab_store::recorded(&conn, case).map_err(|error| error.to_string())?;
        let rows = ContextDb::read_compartments(&conn, &case.harness, &case.session)?;
        let published = lab_store::published(&conn, case, recorded.as_ref())
            .map_err(|error| error.to_string())?;
        artifact(
            dir,
            "recorded.json",
            &json!({"run":recorded,"summaries":published}),
        )?;
        rows
    };
    let job = &mut input.request;
    job.summaries.replace(
        rows.into_iter()
            .filter(|row| u64::try_from(row.end_message).is_ok_and(|end| end < case.from))
            .collect(),
    );
    let reader = job.read_wait.reader(client);
    let entries = match tokio::time::timeout(LOOKUP_TIMEOUT, read_range(&reader, job)).await {
        Ok(Ok(entries)) => entries,
        Ok(Err(reason)) => return Ok(json!({"outcome":"skipped","reason":reason})),
        Err(_) => return Ok(json!({"outcome":"skipped","reason":"transcript read timed out"})),
    };
    if entries
        .first()
        .is_none_or(|entry| entry.ordinal != case.from)
        || entries
            .last()
            .is_none_or(|entry| entry.ordinal != case.until - 1)
        || entries
            .windows(2)
            .any(|pair| pair[0].ordinal >= pair[1].ordinal)
    {
        return Ok(
            json!({"outcome":"skipped","reason":"the runner did not return the full range in order"}),
        );
    }
    let prompts = SummaryPrompts::for_context(job.memory_context.as_ref())?;
    let system = two_pass_system(
        &prompts.system,
        job.language.as_deref(),
        &prompts.categories,
    );
    let references = fit::references(
        &job.summaries,
        &prompts,
        &job.session.session,
        job.from,
        None,
    )?;
    let mut select = routing::summary_select(&job.session.runner, BENCH, &[]);
    select.pin = Some(pin.to_owned());
    let answer = match tokio::time::timeout(LOOKUP_TIMEOUT, client.select(select)).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(reason)) => return Ok(json!({"outcome":"stopped","reason":reason.to_string()})),
        Err(_) => {
            return Ok(json!({"outcome":"stopped","reason":"pinned route selection timed out"}))
        }
    };
    let route = answer.route.route_key();
    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    if route != pin || answer.runner.module != job.session.runner {
        settle_route(
            client,
            &answer.decision_id,
            deadline,
            Outcome::Cancelled,
            &[],
        )
        .await;
        return Ok(
            json!({"outcome":"stopped","reason":format!("routing returned {route} instead of the requested runner and route {pin}")}),
        );
    }
    let sized = fit::routed_window(&answer, MAX_OUTPUT_TOKENS);
    if sized.window.context_window == 0 || sized.output_limit == 0 {
        settle_route(
            client,
            &answer.decision_id,
            deadline,
            Outcome::Cancelled,
            &[],
        )
        .await;
        return Ok(
            json!({"outcome":"stopped","reason":"the pinned route has no context window or output ceiling"}),
        );
    }
    let target = Target {
        model: routing::model_of(&answer),
        decision_id: answer.decision_id,
        output_tokens: sized.output_tokens,
        route_key: answer.route.route_key(),
    };
    let call = Call {
        target: &target,
        child_harness: BENCH,
        window: sized.window,
        deadline,
        system: &system,
        prompts: &prompts,
        references: &references,
        keep_child: false,
        attribution: None,
    };
    let child = Child {
        session: SessionRef::new(
            answer.runner.module,
            BENCH,
            format!("{BENCH}-{}", turn_one::uuid()),
        ),
        payer: crate::client::Payer::Unnamed,
        project_root: job.project_root.clone(),
    };
    let bench = Bench {
        client,
        source,
        dir,
        call,
        child,
    };
    let mut usage = Vec::new();
    let result = bench.run(&input, &entries, &mut usage).await;
    let outcome = if result
        .as_ref()
        .is_ok_and(|status| status["outcome"] == "complete")
    {
        Outcome::Completed
    } else {
        Outcome::Cancelled
    };
    settle_route(client, &target.decision_id, deadline, outcome, &usage).await;
    result
}

struct Bench<'a, C> {
    client: &'a C,
    source: &'a Path,
    dir: &'a Path,
    call: Call<'a>,
    child: Child,
}

impl<C: RunnerClient> Bench<'_, C> {
    async fn turn(
        &self,
        turn: &str,
        prompt: &str,
        second: bool,
        usage: &mut Vec<(String, StepUsage)>,
    ) -> Result<Result<Reply, Value>, String> {
        let started = tokio::time::Instant::now();
        let how = Model {
            send: SendKind::Bench,
            continuation: second,
            creates_child: !second,
            ..self.call.first_model()
        };
        let mut observed = ObservedSend::default();
        let mut spent = None;
        let id = format!("{}:{turn}", self.child.session.session);
        let ended = send_and_wait_inner(
            self.client,
            &self.child,
            &id,
            prompt,
            &how,
            &mut spent,
            Some(&mut observed),
            None,
            None,
        )
        .await;
        if let Some(request) = observed.bench_request {
            artifact(self.dir, &format!("{turn}.request.json"), &request)?;
        }
        let status = match ended {
            Ok(ended) => ended.completed().map_err(CallError::from),
            Err(error) => Err(error),
        };
        artifact(
            self.dir,
            &format!("{turn}.reply.json"),
            &json!({
                "result": observed.bench_terminal, "error": status.as_ref().err().map(|error| format!("{error:?}")),
                "usage": spent, "elapsed_ms": started.elapsed().as_millis(),
            }),
        )?;
        if let Some(used) = spent {
            usage.push((id, used));
        }
        Ok(status.map_err(|error| {
            let stop = matches!(
                error,
                CallError::Summary(SummaryError::AccountWait(_) | SummaryError::NeverRan(_))
            );
            json!({"outcome":if stop {"stopped"} else {"failed"}, "reason":format!("{error:?}")})
        }))
    }

    fn status(&self, turn: &str, value: Value) -> Result<Value, String> {
        artifact(self.dir, &format!("{turn}.status.json"), &value)?;
        Ok(value)
    }

    fn fixed(
        &self,
        job: &Request,
        entries: &[cortexkit_role_compaction::read::Entry],
    ) -> Result<BuiltTurnOne, Value> {
        let intact =
            |built: &BuiltTurnOne| !built.chunk.has_more && built.input == built.chunk.input;
        let call = &self.call;
        if let Ok(Some(built)) = build_turn_one(job, entries, call) {
            if intact(&built)
                && call
                    .window
                    .admits(call.target.output_tokens, call.system, &built.prompt)
            {
                return Ok(built);
            }
        }
        // Fit the whole range instead of treating the ordinary per-run
        // chunk target as a hard cap on an already named range.
        let full = chunk::build_with(
            entries,
            u64::MAX,
            chunk::Lines::PerMessage,
            call.window.counter,
        )
        .ok_or_else(|| json!({"outcome":"skipped", "reason":"no messages to summarize"}))?;
        let tokens = call.window.counter.count(&full.input);
        if let Ok(Some(built)) =
            build_turn_one_with_budget(job, entries, call, full.token_estimate.max(tokens))
        {
            if intact(&built)
                && call
                    .window
                    .admits(call.target.output_tokens, call.system, &built.prompt)
            {
                return Ok(built);
            }
        }
        Err(
            json!({"outcome":"does_not_fit", "reason":"does not fit this model",
            "context_tokens":call.window.context_window,"output_tokens":call.target.output_tokens,
            "chunk_tokens":tokens,"system_tokens":call.window.counter.count(call.system)}),
        )
    }

    async fn run(
        &self,
        input: &SessionInput,
        entries: &[cortexkit_role_compaction::read::Entry],
        usage: &mut Vec<(String, StepUsage)>,
    ) -> Result<Value, String> {
        let job = &input.request;
        let first = match self.fixed(job, entries) {
            Ok(first) => first,
            Err(status) => return self.status("turn-one", status),
        };
        if !self.client.child_session_class(&self.child).await {
            return self.status(
                "turn-one",
                json!({"outcome":"stopped","reason":"runner does not support session_class"}),
            );
        }
        let reply = match self.turn("turn-one", &first.prompt, false, usage).await? {
            Ok(reply) => reply,
            Err(status) => return self.status("turn-one", status),
        };
        if reply.length_capped {
            return self.status(
                "turn-one",
                json!({"outcome":"invalid","reason":"the turn-one reply hit its output limit"}),
            );
        }
        let Some(xml) =
            turn_one::parse_reply_for_model(&reply.text, Some(&self.call.target.model.model))
        else {
            return self.status(
                "turn-one",
                json!({"outcome":"invalid","reason":"the reply is not a turn-one JSON envelope"}),
            );
        };
        let (prior, options) = validation_inputs(job, &first.chunk);
        let validated = match validate_historian_output_for_run(&xml, &first.chunk.validation, &prior, options, None, &self.call.prompts.categories) {
            Ok(validated) => validated,
            Err(error) => return self.status("turn-one", json!({"outcome":"invalid","reason":format!("invalid turn-one reply: {}", error.message)})),
        };
        let mut status = json!({"outcome":"complete","summaries":validated.compartments.len(),"discardedLast":validated.discarded_last,
            "facts":validated.facts.len(),"candidates":0,"anchored":0,
            "printedLines":first.chunk.printed_blocks.len(),"characters":self.call.system.chars().count()+first.prompt.chars().count(),
            "estimatedTokens":self.call.window.counter.count(self.call.system)+self.call.window.counter.count(&first.prompt),
            "packDigest":self.call.prompts.digest});
        let target = self.call.target;
        let Some(project) = job.project.as_ref().filter(|_| job.memory_enabled) else {
            return self.status("turn-one", status);
        };
        let mut next = turn_two::Job {
            owner: job.session.clone(),
            project: project.clone(),
            project_root: job.project_root.clone(),
            continuation: Continuation {
                telemetry: None,
                child: self.child.clone(),
                model: target.model.clone(),
                decision_id: target.decision_id.clone(),
                output_tokens: target.output_tokens,
                history: Some(fit::ContinuationWindow {
                    window: self.call.window,
                    system_tokens: self.call.window.counter.count(self.call.system),
                    history_tokens: self
                        .call
                        .window
                        .counter
                        .count(&first.prompt)
                        .saturating_add(self.call.window.counter.count(&reply.text)),
                }),
                language: job.language.clone(),
                publication_id: String::new(),
                prompts: self.call.prompts.clone(),
                keep_child: false,
            },
            memory_enabled: job.memory_enabled,
            auto_promote: job.auto_promote,
            embedding: input.embedding.clone(),
            authority: input.authority.clone(),
            agent_id: job.agent_id.clone(),
        };
        let started = tokio::time::Instant::now();
        let source = self.source.to_owned();
        let snapshot_project = project.clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            lab_store::snapshot(&source, &snapshot_project, None, lab_store::SNAPSHOT_MAX)
        })
        .await
        .map_err(|error| error.to_string())?;
        let (snapshot, size) = match snapshot {
            Ok(snapshot) => snapshot,
            Err(reason) => {
                self.status("turn-one", status)?;
                return self.status("turn-two", json!({"outcome":"skipped","reason":reason}));
            }
        };
        let mut snapshot_elapsed = started.elapsed();
        let (publication_id, commit) = snapshot
            .with_connection(|conn| {
                let send = turn_one::allocate(
                    conn,
                    &turn_one::SendInput {
                        project,
                        session: &job.session.session,
                        harness: &job.session.harness,
                        carrier: &format!("ck-mc:{}", job.session.runner),
                        chunk: (
                            first.chunk.validation.start_index,
                            first.chunk.validation.end_index,
                        ),
                        model: target.model_json(),
                        child: &self.child.session.session,
                        // A lab run is never followed after a restart.
                        shape: &turn_one::Shape::default(),
                    },
                    now_ms(),
                )?;
                let publication_id = send.publication_id.clone();
                let publication = turn_one::Publication {
                    send,
                    project: project.clone(),
                    session: job.session.session.clone(),
                    blocks: chunk::blocks_sent(&first.chunk, &first.input)
                        .into_iter()
                        .cloned()
                        .collect(),
                    candidates: validated.facts,
                };
                let tx = conn.transaction()?;
                let ranges: Vec<_> = validated
                    .compartments
                    .iter()
                    .map(|row| (row.start_message, row.end_message))
                    .collect();
                // These IDs link temporary facts to temporary summaries; the
                // second turn's prompt and validation do not read summary IDs.
                let ids: Vec<_> = (1..=ranges.len() as i64).collect();
                let commit = turn_one::commit(&tx, &publication, &ids, &ranges, now_ms())?;
                tx.commit()?;
                Ok::<_, rusqlite::Error>((publication_id, commit))
            })
            .map_err(|error| error.to_string())?;
        status["candidates"] = json!(commit.candidates);
        status["anchored"] = json!(commit.anchored);
        next.continuation.publication_id = publication_id;
        let rule = if turn_two::lab_has_facts(&snapshot, &next)? {
            turn_two::lab_workspace_rule(self.client, &next).await
        } else {
            None
        };
        let (snapshot, size) = if let Some(rule) = &rule {
            let started = tokio::time::Instant::now();
            let source = self.source.to_owned();
            let workspace = rule.workspace.clone();
            let extended = tokio::task::spawn_blocking(move || {
                let size = lab_store::add_workspace(&snapshot, &source, &workspace)?;
                Ok::<_, String>((snapshot, size))
            })
            .await
            .map_err(|error| error.to_string())?;
            snapshot_elapsed += started.elapsed();
            match extended {
                Ok(extended) => extended,
                Err(reason) => {
                    self.status("turn-one", status)?;
                    return self.status("turn-two", json!({"outcome":"skipped","reason":reason}));
                }
            }
        } else {
            (snapshot, size)
        };
        status["snapshotBytes"] = json!(size);
        status["snapshotElapsedMs"] = json!(snapshot_elapsed.as_millis());
        let first_status = self.status("turn-one", status)?;
        let Some(prepared) =
            turn_two::prepare_lab(&snapshot, &next, rule.as_ref(), self.source).await?
        else {
            return Ok(first_status);
        };
        let reply = match self.turn("turn-two", &prepared.prompt, true, usage).await? {
            Ok(reply) => reply,
            Err(status) => return self.status("turn-two", status),
        };
        self.status(
            "turn-two",
            turn_two::lab_verdict(self.client, &snapshot, &next, &prepared, &reply)?,
        )
    }
}
