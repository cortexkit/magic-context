//! Production store and runner inputs for the legacy import service.

use std::{path::PathBuf, sync::Arc};

use cortexkit_role_compaction::{
    read::SessionRef,
    rules::{EditCost, ProviderRules, SignedParts},
    setup::{ModelRef, SetupRequest},
    wire::Refusal,
};
use rusqlite::OpenFlags;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    check,
    copies::Copies,
    list::{self, ListFormat},
    project, projects, records,
    records::{db_error, internal},
    run::{RunEngine, RunList},
    scan::{self, Feed, ListingPages},
    service::{Backend, ReplyKey, StoredReply, WriteFailure, WriteRequest},
    view,
    wire::{
        CheckParams, CheckReply, ProjectDone, ProjectParams, ProjectsReply, RunParams, ScanParams,
        ScanReply,
    },
};
use crate::{
    client::RunnerClient,
    context_db::ContextDb,
    module::Module,
    route::{Project, Route},
    transport::SubcRunnerClient,
};

pub(crate) struct Production {
    module: Module<SubcRunnerClient>,
    copies: Copies,
}

impl Production {
    pub(crate) fn new(module: Module<SubcRunnerClient>) -> Self {
        Self {
            module,
            copies: Copies::default(),
        }
    }

    fn paths(&self) -> Result<(PathBuf, Arc<ContextDb>), Refusal> {
        let db = self
            .module
            .import_context()
            .ok_or_else(|| unavailable("mc.db is not open."))?;
        let old = crate::storage_paths::old_context_db_path().map_err(unavailable)?;
        Ok((old, db))
    }

    fn engine(&self) -> Result<Arc<RunEngine>, Refusal> {
        let (old_store_path, module) = self.paths()?;
        let (_, session_store) = self
            .module
            .store_paths()
            .ok_or_else(|| unavailable("sessions.db is not open."))?;
        Ok(Arc::new(RunEngine {
            old_store_path,
            module,
            session_store,
            journal: self.module.journal().clone(),
            copies: self.copies.clone(),
        }))
    }
}

fn unavailable(reason: impl std::fmt::Display) -> Refusal {
    Refusal::new(
        "store_unavailable",
        format!("Import storage is unavailable: {reason}"),
        Some(json!({"cause":"unreadable"})),
    )
}

#[async_trait::async_trait]
impl Backend for Production {
    async fn scan(&self, params: ScanParams) -> Result<ScanReply, Refusal> {
        let (old, module) = self.paths()?;
        scan::scan(params, self.module.runner_client(), &old, module).await
    }

    async fn projects(&self) -> Result<ProjectsReply, Refusal> {
        let (old, module) = self.paths()?;
        projects::projects(self.module.runner_client(), &old, module).await
    }

    async fn check(&self, params: CheckParams) -> Result<CheckReply, Refusal> {
        let (old, module) = self.paths()?;
        check::check(params, &old, module).await
    }

    async fn load_reply(
        &self,
        request: &WriteRequest,
        key: &ReplyKey,
    ) -> Result<Option<StoredReply>, Refusal> {
        if let WriteRequest::Run(request) = request {
            return self.engine()?.load_reply(request).await;
        }
        let (_, module) = self.paths()?;
        let path = module.path.clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || {
            let db =
                crate::sqlite_checkpoint::open_context(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(db_error)?;
            records::project_reply(&db, &key).map_err(db_error)
        })
        .await
        .map_err(internal)?
    }

    async fn project(&self, params: &ProjectParams) -> Result<ProjectDone, Refusal> {
        let (old, module) = self.paths()?;
        let module = tokio::task::spawn_blocking(move || ContextDb::open_for_move(&module.path))
            .await
            .map_err(internal)?
            .map_err(unavailable)?;
        project::project(params.clone(), &old, Arc::new(module), &self.copies).await
    }

    async fn store_project_reply(
        &self,
        key: &ReplyKey,
        reply: &StoredReply,
    ) -> Result<(), Refusal> {
        let (_, module) = self.paths()?;
        let key = key.clone();
        let reply = StoredReply {
            digest: reply.digest.clone(),
            bytes: reply.bytes.clone(),
        };
        tokio::task::spawn_blocking(move || {
            let db = ContextDb::open_for_move(&module.path).map_err(unavailable)?;
            db.with_connection(|db| records::store_project_reply(db, &key, &reply))
                .map_err(db_error)
        })
        .await
        .map_err(internal)?
    }

    async fn run(&self, request: &RunParams, digest: &str) -> Result<Vec<u8>, Refusal> {
        self.run_with_step(request, digest)
            .await
            .map_err(WriteFailure::into_refusal)
    }

    async fn load_reply_with_step(
        &self,
        request: &WriteRequest,
        key: &ReplyKey,
    ) -> Result<Option<StoredReply>, WriteFailure> {
        if let WriteRequest::Run(request) = request {
            return self.engine()?.load_reply_with_step(request).await;
        }
        self.load_reply(request, key)
            .await
            .map_err(WriteFailure::at("records"))
    }

    async fn run_with_step(
        &self,
        request: &RunParams,
        digest: &str,
    ) -> Result<Vec<u8>, WriteFailure> {
        let engine = self.engine()?;
        let db = engine.module.clone();
        let settings = self.module.settings();
        let route = import_route(request);
        engine
            .run_guarded_with_step(
                Some(self.module.clone()),
                request.clone(),
                digest.into(),
                || read_list(self.module.runner_client(), request),
                move |input| {
                    let setup = import_setup(&input.legacy_usage);
                    view::build(db, &settings, &route, &setup, input)
                },
            )
            .await
    }
}

const THALAMUS: &str = "thalamus-harness";
const MODEL_RUNNER: &str = "broca";
const LIST_SOURCES: &str = "import.list_sources";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagementResult {
    result: Value,
}

#[async_trait::async_trait]
impl ListingPages for SubcRunnerClient {
    async fn page(&self, feed: Feed, after: Option<&str>, limit: u16) -> Result<Value, Refusal> {
        let mut params = json!({"harness": feed.request_harness(), "limit": limit});
        if let Some(after) = after {
            params["after"] = after.into();
        }
        let runner = if feed == Feed::OhMyPi {
            MODEL_RUNNER
        } else {
            THALAMUS
        };
        let bytes = self
            .import_management(runner, LIST_SOURCES, &params)
            .await
            .map_err(listing_error)?;
        Ok(serde_json::from_slice::<ManagementResult>(&bytes)
            .map_err(listing_error)?
            .result)
    }
}

fn listing_error(error: impl std::fmt::Display) -> Refusal {
    Refusal::new(
        "not_ready",
        format!("The source listing is unavailable: {error}"),
        None,
    )
}

async fn read_list(client: &SubcRunnerClient, request: &RunParams) -> Result<RunList, Refusal> {
    let dest = &request.destination;
    let format = list_format(request)?;
    let chat = SessionRef::new(&dest.runner, &dest.harness, &dest.session);
    let list = list::read(dest, &request.list, format, |params| {
        let chat = &chat;
        async move {
            match format {
                ListFormat::Thalamus => {
                    let reply = client
                        .import_management(
                            THALAMUS,
                            crate::harness_switch::list::LIST_PAGE,
                            &params,
                        )
                        .await?;
                    crate::transport::decode_list_page(&reply)
                }
                ListFormat::ModelRunner => client.harness_move_list_page(chat, params).await,
            }
        }
    })
    .await
    .map_err(|error| match error {
        super::wire::Refusal::ListUnreadable { message } => {
            Refusal::new("list_unreadable", message, None)
        }
        _ => internal("Unexpected list-page refusal."),
    })?;
    let opencode_db = if request.source.harness == "opencode2" {
        scan::opencode_db(client).await
    } else {
        None
    };
    Ok(RunList { list, opencode_db })
}

fn list_format(request: &RunParams) -> Result<ListFormat, Refusal> {
    match (
        request.list.served_by,
        request.source.harness.as_str(),
        request.destination.runner.as_str(),
    ) {
        (super::wire::ServedBy::Destination, "opencode2" | "pi", THALAMUS) => {
            Ok(ListFormat::Thalamus)
        }
        (super::wire::ServedBy::Destination, "oh-my-pi", MODEL_RUNNER) => {
            Ok(ListFormat::ModelRunner)
        }
        _ => Err(Refusal::new(
            "list_unreadable",
            "The destination runner does not support imports from this source harness.",
            None,
        )),
    }
}

fn import_route(request: &RunParams) -> Route {
    let dest = &request.destination;
    Route {
        session: SessionRef::new(&dest.runner, &dest.harness, &dest.session),
        project: Some(Project {
            id: request.project_id.clone(),
            root: String::new(),
        }),
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: Some(request.agent_id.clone()),
    }
}

// With no recorded usage, use the module's minimum routed history window
// rather than guessing a destination model. An over-limit ride can shrink
// the installed view before a request on a smaller destination window.
const DEFAULT_IMPORT_HEAD_WINDOW: u64 = crate::routing::SUMMARY_CONTEXT_WINDOW;

fn import_setup(usage: &super::run::LegacyUsage) -> SetupRequest {
    let model = usage
        .model
        .as_deref()
        .and_then(|key| key.split_once('/'))
        .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
        .map_or_else(
            || ModelRef::new("import", "unselected"),
            |(provider, model)| ModelRef::new(provider, model),
        );
    SetupRequest::new(
        crate::catalog::Preset::Head.as_str(),
        model,
        usage.usable.unwrap_or(DEFAULT_IMPORT_HEAD_WINDOW),
        0,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_list_routing_refuses_mismatched_harness_runner_pairs() {
        let body = include_bytes!("../../testdata/mc-import-v1/run.request.json");
        let super::super::wire::Request::Run(mut request) =
            super::super::wire::Request::decode(body).unwrap()
        else {
            panic!("expected import.run fixture");
        };
        for harness in ["opencode2", "pi", "oh-my-pi"] {
            request.source.harness = harness.into();
            for runner in [THALAMUS, MODEL_RUNNER, "other"] {
                request.destination.runner = runner.into();
                match (harness, runner, list_format(&request)) {
                    ("opencode2" | "pi", THALAMUS, Ok(ListFormat::Thalamus))
                    | ("oh-my-pi", MODEL_RUNNER, Ok(ListFormat::ModelRunner)) => (),
                    ("opencode2" | "pi", THALAMUS, result) | ("oh-my-pi", MODEL_RUNNER, result) => {
                        panic!("{harness} to {runner} should be allowed: {result:?}");
                    }
                    (_, _, Err(refusal)) => assert_eq!(refusal.code, "list_unreadable"),
                    (_, _, Ok(format)) => {
                        panic!("{harness} to {runner} must not fetch a {format:?} list");
                    }
                }
            }
        }
    }

    #[test]
    fn import_render_hints_use_the_matching_legacy_usage_or_the_default() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE session_meta(session_id TEXT, harness TEXT, last_observed_model_key TEXT, last_usage_context_limit INTEGER);
            INSERT INTO session_meta VALUES ('old','opencode','proxy/vendor/large',1000000);").unwrap();
        let source = super::super::wire::Source {
            harness: "opencode2".into(),
            session: "old".into(),
        };
        let setup =
            import_setup(&super::super::run::LegacyUsage::read(Some(&db), &source).unwrap());
        assert_eq!(
            (&*setup.model.provider, &*setup.model.model),
            ("proxy", "vendor/large")
        );
        assert_eq!(setup.context_window - setup.output_reserve, 1_000_000);

        let source = super::super::wire::Source {
            harness: "pi".into(),
            ..source
        };
        let setup =
            import_setup(&super::super::run::LegacyUsage::read(Some(&db), &source).unwrap());
        assert_eq!(
            setup.context_window - setup.output_reserve,
            DEFAULT_IMPORT_HEAD_WINDOW
        );
        assert_eq!(setup.model.provider, "import");
    }
}
