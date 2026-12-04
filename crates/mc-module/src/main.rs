//! ck-mc: serve Magic Context's compaction provider over the subc daemon.
//!
//! `ck-mc move-in` instead moves one session that ran under the standalone
//! plugin to a runner, where ck-mc manages it (see `mc_module::move_in`): it
//! reads the request as JSON on standard input and prints the first view and
//! tag checkpoint for the runner's own move. Run it with ck-mc and the
//! session's host stopped.

#![forbid(unsafe_code)]

use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;

use std::sync::Arc;

use mc_module::child_scopes::ChildScopes;
use mc_module::config::{Config, Loader};
use mc_module::context_db::ContextDb;
use mc_module::module::{build_dreamer_runtime, Module};
use mc_module::storage_paths::{context_db_path, store_path};
use mc_module::store::Store;
use mc_module::transport::{manifest_for, Handler, SubcRunnerClient};

const DEFAULT_MODULE_ID: &str = mc_module::MODULE_ID;
const ROLLBACK_USAGE: &str = "Usage: ck-mc rollback-context-113 --db PATH [--check]\n\
                              Downgrade context.db from schema 113 to 112, dropping stretch texts that a 113 build will write again.\n\
                              An older build can still replay a history block containing super summaries until that session's next full rebuild; the apps cannot name those texts until then.\n\
                              --check verifies the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it.\n\
                              Stop every program using the store before running this command.";
const ROLLBACK_114_USAGE: &str = "Usage: ck-mc rollback-context-114 --db PATH [--check] [--give-up-deleted-record]\n\
                              Downgrade context.db from schema 114 to 113, dropping the record of which agent each session belongs to; a 114 build records it again.\n\
                              Run it before rollback-context-113 when going back further.\n\
                              It refuses while a retired agent's chat is being deleted: start this build first so it finishes.\n\
                              It refuses when chats of retired agents were deleted, unless --give-up-deleted-record says that record may go; a deleted chat id could then be started again here.\n\
                              --check verifies the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it.\n\
                              Stop every program using the store before running this command.";

/// An error that names a store path a person may need to copy from stderr.
struct CliPathRefusal(String);

impl fmt::Display for CliPathRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl fmt::Debug for CliPathRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A Result returned from main prints its error with Debug. Keep the
        // quotes and control-character escapes, but let Windows paths be copied.
        #[cfg(windows)]
        {
            formatter.write_str(&format!("{:?}", self.0).replace("\\\\", "\\"))
        }
        #[cfg(not(windows))]
        {
            fmt::Debug::fmt(&self.0, formatter)
        }
    }
}

impl Error for CliPathRefusal {}

#[derive(Debug)]
struct IncompleteMove(String);

impl fmt::Display for IncompleteMove {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for IncompleteMove {}

fn main() -> Result<ExitCode, Box<dyn Error + Send + Sync>> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // Before any command starts a thread or a runtime (see
    // `mc_module::thread_protection`). Commands that only print run after it
    // too, so every path out of `main` starts from a protected thread.
    if let Err(error) = mc_module::thread_protection::protect_current_thread() {
        eprintln!("ck-mc: could not protect the main thread: {error}");
        return Ok(ExitCode::FAILURE);
    }
    let started = tokio::time::Instant::now();
    let mut args = std::env::args_os().skip(1).peekable();
    let command = args.next();
    if command.as_deref() == Some(std::ffi::OsStr::new("lab"))
        && args.peek().is_some_and(|arg| arg == "history")
    {
        return Ok(mc_module::summary::history_lab::run(args.skip(1)));
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("rollback-context-114")) {
        return Ok(match rollback_context_114(args) {
            Ok(message) => {
                println!("{message}");
                ExitCode::SUCCESS
            }
            Err(message) => {
                eprintln!("ck-mc rollback-context-114: {message}");
                ExitCode::FAILURE
            }
        });
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("rollback-context-113")) {
        return Ok(match rollback_context_113(args) {
            Ok(message) => {
                println!("{message}");
                ExitCode::SUCCESS
            }
            Err(message) => {
                eprintln!("ck-mc rollback-context-113: {message}");
                ExitCode::FAILURE
            }
        });
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("doctor")) {
        return Ok(mc_module::doctor::run(&args.collect::<Vec<_>>()));
    }
    match run_module_cli(started) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(error) => match error.downcast_ref::<IncompleteMove>() {
            Some(incomplete) => {
                eprintln!(
                    "{}",
                    serde_json::json!({"code":"move_incomplete", "message":incomplete.0, "detail":{"rerun":true}})
                );
                Ok(ExitCode::FAILURE)
            }
            None => Err(error),
        },
    }
}

fn rollback_context_113(args: impl IntoIterator<Item = OsString>) -> Result<String, String> {
    use mc_module::context_db;

    let Some((path, check)) = rollback_args(args, ROLLBACK_USAGE)? else {
        return Ok(ROLLBACK_USAGE.into());
    };
    if check {
        context_db::check_rollback_context_113(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(format!(
            "{}: would downgrade schema 113 to 112 and drop history_stretches",
            path.display()
        ))
    } else {
        let dropped = context_db::rollback_context_113(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(format!(
            "{}: downgraded schema 113 to 112; dropped {dropped} history_stretches rows",
            path.display()
        ))
    }
}

fn rollback_context_114(args: impl IntoIterator<Item = OsString>) -> Result<String, String> {
    use mc_module::context_db;

    let mut give_up_deleted = false;
    let args: Vec<OsString> = args
        .into_iter()
        .filter(|arg| {
            let flag = arg == "--give-up-deleted-record";
            give_up_deleted |= flag;
            !flag
        })
        .collect();
    let Some((path, check)) = rollback_args(args, ROLLBACK_114_USAGE)? else {
        return Ok(ROLLBACK_114_USAGE.into());
    };
    if check {
        context_db::check_rollback_context_114_with(&path, give_up_deleted)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(format!(
            "{}: would downgrade schema 114 to 113 and drop session_agent",
            path.display()
        ))
    } else {
        let dropped = context_db::rollback_context_114_with(&path, give_up_deleted)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        // The stored memory contexts beside it lose the retire's mark too.
        let sessions = mc_module::storage_paths::store_path(&path)?;
        let unmarked = mc_module::store::rollback_agent_gone(&sessions)
            .map_err(|error| format!("{}: {error}", sessions.display()))?;
        Ok(format!(
            "{}: downgraded schema 114 to 113; dropped {dropped} session_agent rows; cleared the retire mark of {unmarked} stored memory contexts",
            path.display()
        ))
    }
}

/// A rollback command's `--db PATH` and `--check`; `None` when it asked
/// for help.
fn rollback_args(
    args: impl IntoIterator<Item = OsString>,
    usage: &str,
) -> Result<Option<(PathBuf, bool)>, String> {
    let mut args = args.into_iter();
    let mut path = None;
    let mut check = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(None),
            Some("--db") if path.is_none() => {
                let value = args
                    .next()
                    .filter(|value| {
                        !value.is_empty() && !value.as_encoded_bytes().starts_with(b"-")
                    })
                    .ok_or(usage)?;
                path = Some(PathBuf::from(value));
            }
            Some("--check") if !check => check = true,
            _ => return Err(usage.into()),
        }
    }
    Ok(Some((path.ok_or(usage)?, check)))
}

fn run_module_cli(started: tokio::time::Instant) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Development tool: run an experiment in the already running module,
    // without starting a second module or opening a context store here.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("lab")) {
        match lab_run() {
            Ok(folder) => println!("{folder}"),
            Err(error) => {
                eprintln!("ck-mc lab run: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("tag-floor") {
        return tag_floor();
    }
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--print-templates")
    {
        for line in mc_module::nudges::template_report() {
            println!("{line}");
        }
        return Ok(());
    }
    if std::env::args().skip(1).any(|arg| arg == "--version") {
        println!("{}", mc_module::version_line());
        return Ok(());
    }
    if std::env::args().skip(1).any(|arg| arg == "--print-fences") {
        println!(
            "context.db={} sessions.db={}",
            mc_module::context_db::SCHEMA_VERSION,
            mc_module::store::SCHEMA_VERSION
        );
        return Ok(());
    }
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--print-tool-pins")
    {
        for line in mc_module::catalog::pin_report() {
            println!("{line}");
        }
        return Ok(());
    }
    #[cfg(unix)]
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
    if std::env::args().nth(1).as_deref() == Some("rekey-runner") {
        return rekey_runner();
    }
    // Read and close the inherited pipe carrying the daemon's launch nonce before
    // initialization can spawn helpers that would inherit the pipe too.
    let _ = subc_client_rs::launch_nonce();
    let logger = match cortexkit_log::init_from_env() {
        Ok(logger) => logger,
        Err(cortexkit_log::InitError::ModuleIdNotInEnvironment) => {
            let logger = cortexkit_log::init(cortexkit_log::Config::for_module(DEFAULT_MODULE_ID))?;
            tracing::info!("SUBC_MODULE_ID absent; using magic-context for local module logging");
            logger
        }
        Err(error) => return Err(error.into()),
    };
    tracing::info!("mc-module: logger initialized");
    let log_permissions = mc_module::private_permissions::tighten_tree(logger.logs_dir());
    tracing::info!(
        tightened = log_permissions.tightened,
        failures = log_permissions.failures,
        "mc-module: log permission tightening"
    );
    if std::env::args().nth(1).as_deref() == Some("move-in") {
        return move_in();
    }
    let module = tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(mc_module::thread_protection::runtime_thread_start)
        .enable_all()
        .build()?;
    let dreamer = build_dreamer_runtime()?;
    let result = module.block_on(serve(dreamer.handle(), started));
    // Stop maintenance while the runtime that owns its lease watches and
    // transport is still alive. Unfinished runs are recovered on startup.
    drop(dreamer);
    result
}

fn lab_args(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<(&'static str, PathBuf), String> {
    let verb = args.next();
    let command = match verb.as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("run") => "dreamer_lab_run",
        Some("summary") => "summary_lab_run",
        _ => return Err("expected run or summary followed by an absolute spec path".into()),
    };
    let spec = args.next().map(PathBuf::from);
    if spec.is_none() || args.next().is_some() {
        return Err("expected run or summary followed by an absolute spec path".into());
    }
    let spec = spec.expect("checked spec argument");
    if !spec.is_absolute() {
        return Err("spec path must be absolute".into());
    }
    Ok((command, spec))
}

fn lab_run() -> Result<String, String> {
    use mc_module::transport::EstablishedRefusal;
    use serde_json::json;
    use subc_client_rs::{CallOptions, ConsumerOptions, SubcConsumer};
    use subc_protocol::{BindIdentity, RouteTarget};

    let (command, spec) = lab_args(std::env::args_os().skip(2))?;
    let spec = spec.to_str().ok_or("spec path must be UTF-8")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .on_thread_start(mc_module::thread_protection::runtime_thread_start)
        .enable_all()
        .build()
        .map_err(|_| "could not start the local daemon client")?;
    runtime.block_on(async {
        let consumer = SubcConsumer::connect_default_local(ConsumerOptions::default())
            .await
            .map_err(|_| "could not connect to the local daemon socket")?;
        let request = serde_json::to_vec(&json!({"method":"commands.run","params":{
            "id":command,"args":{"spec":spec}
        }}))
        .expect("lab command serializes");
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: DEFAULT_MODULE_ID.to_owned(),
                },
                BindIdentity::new("ck-mc-lab", "operator"),
                request,
                CallOptions::default(),
            )
            .await;
        consumer.close().await;
        let bytes = match reply {
            Ok(bytes) => bytes,
            Err(error) => {
                if let Some(body) = error
                    .established_refusal()
                    .or_else(|| error.route_open_refusal())
                {
                    return Err(format!("{}: {}", body.code, body.message));
                }
                // Do not dump the SDK's connection details or error payloads.
                return Err(
                    "local daemon request failed; check the output directory before retrying"
                        .into(),
                );
            }
        };
        let reply: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| "invalid lab reply from Magic Context")?;
        if reply.get("outcome").and_then(serde_json::Value::as_str) != Some("started") {
            return Err("Magic Context did not start the lab".into());
        }
        reply
            .get("out_dir")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "Magic Context did not return the output folder".into())
    })
}

async fn serve(
    dreamer: &tokio::runtime::Handle,
    started: tokio::time::Instant,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let connection_file = subc_arg().ok_or("missing --subc <connection-file>")?;
    let module_id = std::env::var(subc_protocol::SUBC_MODULE_ID_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MODULE_ID.to_owned());
    let context_path = context_db_path().map_err(CliPathRefusal)?;
    let sessions_path = store_path(&context_path).map_err(CliPathRefusal)?;
    // One process serves these stores: taken before either is opened, held
    // until this process ends ([`mc_module::serving_lock`]).
    let _serving = mc_module::serving_lock::acquire(&context_path, mc_module::serving_lock::WAIT_BOUND)
        .await
        .map_err(|error| {
            if error.starts_with("serving_lock_held") {
                tracing::error!(%error, "ck-mc: the serving lock is held by another process; this one does not serve");
            } else {
                tracing::error!(%error, "ck-mc: the serving lock could not be taken; this one does not serve");
            }
            error
        })?;
    // With managed settings, a 0.49-shaped user file is converted once,
    // before ck-mc connects to the daemon or reads its settings.
    #[cfg(feature = "managed-settings")]
    let settings = {
        let settings = Loader::from_environment();
        let data_dir = data_dir(&context_path);
        mc_module::config::managed::rewrite_0_49(settings.user_path(), &data_dir);
        settings.managed(&data_dir)
    };
    let db = open_context_db(&context_path).map_err(CliPathRefusal)?;
    let store = Store::open(&sessions_path).map_err(CliPathRefusal)?;
    // Moves are enforced in every build: the journal is read before any
    // session is served, so a session a move holds is refused from the
    // first request on. Serving new moves is a separate switch.
    let agent_data = mc_module::agent_data::switch_from_environment();
    let child_scopes = Arc::new(ChildScopes::new(module_id.clone()));
    let client = SubcRunnerClient::new(connection_file.clone(), Arc::clone(&child_scopes))
        .on_current_runtime();
    let run_end_waits = client.run_end_waits();
    // The replica task reaches ck-bus and the vault over the same
    // connection to the daemon.
    let replica_consumer = client.shared_consumer();
    // API keys the user's file names as `{vault:<credential id>}` are read
    // from the vault over the client's own connection to the daemon.
    let vault = mc_module::vault::Vault::new(Arc::new(mc_module::vault::Claustrum::over(
        client.shared_consumer(),
    )));
    #[cfg(not(feature = "managed-settings"))]
    let settings = Loader::from_environment();
    // The retire's fence, the move journal, the sweep of ended cuts and the
    // chats a retire closed, in the order the tests' restart uses too
    // ([`mc_module::start::start`]); an error there stops the module before
    // it serves.
    let module = mc_module::start::start(db, &context_path, agent_data, |db, journal| {
        if let Err(error) = db.mark_stretch_rewrites(mc_module::summary::account_wait::now_ms()) {
            tracing::error!(
                %error,
                "ck-mc: existing history texts were not marked for rewriting; module continues, rewriting is off until the next start"
            );
        }
        if let Some(data_dir) = context_path.parent() {
            let _ = mc_module::engram_catalog::write_catalog_at_startup(data_dir);
        }
        Module::with_journal(
            client,
            Config::Files(settings.with_vault(Arc::clone(&vault))),
            Some(db),
            Some(store),
            journal,
            agent_data,
        )
    })?;
    // Share one bus connection: ck-bus revokes the module's old credential
    // whenever it issues a new credential. The dreamer announces docs proposals,
    // memory changes wake other modules, Entorhinal sends change markers, and
    // runners announce run ends on this connection.
    let bus = Arc::new(mc_module::bus::Bus::through_ckbus(
        connection_file.clone(),
        started,
    ));
    // Register before any background work starts. Under a daemon that hands
    // ck-mc a registration channel, every outbound connection is bound with a
    // claim minted on this registration, so a connection opened before it
    // exists is refused. The daemon's requests wait unread until `serve` is
    // awaited below, after the background work is started.
    let (handle, serve) = subc_client_rs::serve_with_handle(
        &connection_file,
        manifest_for(&module_id, agent_data),
        Handler::new(module.clone()).with_bus(Arc::clone(&bus)),
    )
    .await?;
    // ck-mc's child scopes are published through its serving connection.
    child_scopes.install(handle);
    // Registered, so the connection the vault reads go over can be bound.
    vault.start();
    module.spawn_upkeep();
    module.spawn_quiet_carry_sweep();
    module.publish_docs_notices_with(mc_module::bus::DocsNotices::over(Arc::clone(&bus)));
    // Each child session ck-mc starts is attributed in context.db, and the
    // fact goes out on the bus for Astrocyte.
    module.publish_attribution_with(mc_module::bus::AttributionEvents::over(Arc::clone(&bus)));
    module.spawn_memory_wakes(Arc::clone(&bus));
    // Memories travel to the user's other computers through the hub, in a
    // build with the memory-replica feature; the box id comes from the bus.
    let replica = module.spawn_replica(replica_consumer.clone(), Arc::clone(&bus));
    mc_module::bus::spawn_run_end_reader(Arc::clone(&bus), run_end_waits);
    module.spawn_dreamer(dreamer).await?;
    module.spawn_legacy_projects(replica_consumer);
    let registry_watch = module.spawn_entorhinal_follow(Arc::clone(&bus));
    // An install a move started before a crash is finished in every build:
    // its sessions are refused until it is.
    module.spawn_move_recovery();
    // A retired agent's chats are deleted here; the check follows
    // Entorhinal's agent-identity marker.
    let retire_watch = module.spawn_retire(Arc::clone(&bus));
    let result = serve.await;
    drop(registry_watch);
    drop(retire_watch);
    tokio::join!(bus.close_retiring(), async {
        if let Some(replica) = replica {
            replica.stop().await;
        }
        module.flush_app_snapshots().await;
    });
    result?;
    Ok(())
}

fn move_in() -> Result<(), Box<dyn Error + Send + Sync>> {
    let context_path = context_db_path()?;
    // A move installs a head into the store its summaries already live in;
    // a machine without one has nothing to move into.
    if !context_path.exists() {
        return Err(MISSING_STORE.into());
    }
    let request: Result<mc_module::move_in::MoveRequest, _> =
        serde_json::from_reader(std::io::stdin());
    let translated = request
        .as_ref()
        .is_ok_and(mc_module::move_in::MoveRequest::translates_ids);
    let (db, store) = if translated {
        let db = ContextDb::open_for_move(&context_path)?;
        let store = Store::open_for_move(&store_path(&context_path).map_err(CliPathRefusal)?)?;
        (db, store)
    } else {
        let db = open_context_db(&context_path)?;
        let store = Store::open(&store_path(&context_path).map_err(CliPathRefusal)?)?;
        (db, store)
    };
    let request = request?;
    // The session's rows are rewritten under both the harness it runs as and
    // the one the plugin kept it under; a move holding either is refused.
    let source_harness = request
        .source_harness
        .as_deref()
        .unwrap_or(&request.session.harness);
    let source_session = request
        .source_session
        .as_deref()
        .unwrap_or(&request.session.session);
    if !(request.source_runner_entries && request.changes_name()) {
        mc_module::agent_data::refuse_offline(
            &context_path,
            [
                (
                    request.session.harness.as_str(),
                    request.session.session.as_str(),
                ),
                (source_harness, source_session),
            ],
        )?;
    }
    let settings = Loader::from_environment();
    // Without the daemon, managed settings come from the last view a run
    // applied, or the defaults.
    #[cfg(feature = "managed-settings")]
    let settings = settings.managed_offline(&data_dir(&context_path));
    let moved = mc_module::move_in::move_in(db, &store, &Config::Files(settings), &request)
        .map_err(|error| -> Box<dyn Error + Send + Sync> {
            match error.strip_prefix(mc_module::move_in::MOVE_INCOMPLETE) {
                Some(message) => Box::new(IncompleteMove(message.trim_start().into())),
                None => error.into(),
            }
        })?;
    println!("{}", serde_json::to_string(&moved)?);
    Ok(())
}

/// ck-mc's data folder, where `context.db` lives.
#[cfg(feature = "managed-settings")]
fn data_dir(context_path: &std::path::Path) -> PathBuf {
    context_path
        .parent()
        .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf)
}

fn rekey_runner() -> Result<(), Box<dyn Error + Send + Sync>> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{}", mc_module::rekey::HELP);
        return Ok(());
    }
    let request = mc_module::rekey::Request::parse(args)?;
    let context = context_db_path()?;
    mc_module::agent_data::refuse_offline(
        &context,
        request
            .sessions
            .iter()
            .map(|session| (request.harness.as_str(), session.as_str())),
    )?;
    let store = store_path(&context).map_err(CliPathRefusal)?;
    let summary = mc_module::rekey::rekey_runner(&store, &context, &request)?;
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

fn tag_floor() -> Result<(), Box<dyn Error + Send + Sync>> {
    const HELP: &str = "Usage: ck-mc tag-floor --harness <harness> --session <session id>";
    let args: Vec<String> = std::env::args().skip(2).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let usage = || -> ! {
        eprintln!("{HELP}");
        std::process::exit(2);
    };
    let (mut harness, mut session) = (None, None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--harness" => &mut harness,
            "--session" => &mut session,
            _ => usage(),
        };
        let value = args
            .next()
            .filter(|value| !value.is_empty() && !value.starts_with('-'))
            .unwrap_or_else(|| usage());
        if slot.replace(value).is_some() {
            usage();
        }
    }
    let harness = harness.unwrap_or_else(|| usage());
    let session = session.unwrap_or_else(|| usage());
    let path = context_db_path()?;
    if !path.try_exists()? {
        return Err(MISSING_STORE.into());
    }
    // ContextDb startup writes to the shared store. Move preparation needs
    // this read without module startup or opening sessions.db.
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let (tag_floor, tags) = mc_module::move_in::tag_floor(&conn, &harness, &session)?;
    println!(
        "{}",
        serde_json::json!({"harness": harness, "session": session, "tag_floor": tag_floor, "tags": tags})
    );
    Ok(())
}

/// The refusal of a command that needs an existing store.
const MISSING_STORE: &str = "Magic Context has no context.db. Run `npx @cortexkit/magic-context doctor store init`, then restart ck-mc.";

fn open_context_db(path: &std::path::Path) -> Result<ContextDb, String> {
    // From 0.50 the module owns the store: a machine without one gets a new
    // one, and a store the 0.49 plugin left behind is migrated on open.
    if !path.exists() {
        tracing::info!(path = %path.display(), "ck-mc: creating context.db");
        return ContextDb::create(path);
    }
    ContextDb::open(path)
}

fn subc_arg() -> Option<PathBuf> {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--subc" {
            return args.next().map(PathBuf::from);
        }
    }
    None
}

#[cfg(test)]
mod rollback_tests {
    use super::*;

    #[test]
    fn rollback_help_explains_frozen_history_and_app_attribution() {
        let output = rollback_context_113(["--help".into()]).unwrap();
        assert!(output.contains("older build can still replay"), "{output}");
        assert!(output.contains("next full rebuild"), "{output}");
        assert!(output.contains("apps cannot name"), "{output}");
    }

    #[test]
    fn rollback_check_on_114_then_113_does_not_change_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        drop(ContextDb::create(&path).unwrap());
        let before = std::fs::read(&path).unwrap();
        let db = || ["--db".into(), path.clone().into_os_string()];

        let output = rollback_context_114(db().into_iter().chain(["--check".into()])).unwrap();
        assert!(
            output.contains("would downgrade schema 114 to 113"),
            "{output}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let error = rollback_context_113(db().into_iter().chain(["--check".into()])).unwrap_err();
        assert!(error.contains("found 114"), "{error}");

        let output = rollback_context_114(db()).unwrap();
        assert!(
            output.contains("downgraded schema 114 to 113; dropped 0 session_agent rows"),
            "{output}"
        );
        let error = rollback_context_114(db().into_iter().chain(["--check".into()])).unwrap_err();
        assert!(error.contains("found 113"), "{error}");
        let before = std::fs::read(&path).unwrap();
        let output = rollback_context_113(db().into_iter().chain(["--check".into()])).unwrap();
        assert!(
            output.contains("would downgrade schema 113 to 112"),
            "{output}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let output = rollback_context_113(db()).unwrap();
        assert!(
            output.contains("downgraded schema 113 to 112; dropped 0 history_stretches rows"),
            "{output}"
        );
        let error = rollback_context_113(db().into_iter().chain(["--check".into()])).unwrap_err();
        assert!(error.contains("found 112"), "{error}");
    }

    #[test]
    fn rollback_check_refuses_a_missing_file_without_creating_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.db");
        let error = rollback_context_113([
            "--db".into(),
            path.clone().into_os_string(),
            "--check".into(),
        ])
        .unwrap_err();
        assert!(error.contains("missing.db"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn rollback_without_db_refuses_with_usage() {
        let error = rollback_context_114([]).unwrap_err();
        assert!(
            error.contains("Usage: ck-mc rollback-context-114 --db PATH"),
            "{error}"
        );
        let output = rollback_context_114(["--help".into()]).unwrap();
        assert!(output.contains("before rollback-context-113"), "{output}");
        let error = rollback_context_113([]).unwrap_err();
        assert!(
            error.contains("Usage: ck-mc rollback-context-113 --db PATH"),
            "{error}"
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn review_1201_cli_missing_spec_names_both_lab_verbs() {
        for verb in ["run", "summary"] {
            let error = super::lab_args(std::iter::once(verb.into())).unwrap_err();
            assert_eq!(
                error,
                "expected run or summary followed by an absolute spec path"
            );
        }
    }
    use super::CliPathRefusal;
    use super::{ContextDb, Module, SubcRunnerClient};

    /// Every way into `ck-mc` that does not serve is named here; anything
    /// else reaches `serve`, which takes the serving lock before it opens
    /// either store. A new entry point fails this test until it is named as
    /// not serving, or serves through `serve`; nothing but `serve` takes the
    /// lock.
    #[test]
    fn only_serve_takes_the_serving_lock_and_it_does_so_before_opening_the_stores() {
        const NOT_SERVING: &[&str] = &[
            "lab",
            // `lab history`
            "history",
            "rollback-context-114",
            "rollback-context-113",
            "doctor",
            "tag-floor",
            "--print-templates",
            "--version",
            "--print-fences",
            "--print-tool-pins",
            "rekey-runner",
            "move-in",
        ];
        // Read with LF line ends whatever the checkout wrote (Git for
        // Windows checks text files out with CRLF): the scan looks for "\n}\n".
        let source = include_str!("main.rs").replace("\r\n", "\n");
        let source = source.as_str();
        let body = |name: &str| {
            let start = source
                .find(&format!("fn {name}("))
                .unwrap_or_else(|| panic!("no fn {name}"));
            let end = source[start..]
                .find("\n}\n")
                .map_or(source.len(), |end| start + end);
            &source[start..end]
        };
        // The literal arguments main and run_module_cli dispatch on.
        let mut found = std::collections::BTreeSet::new();
        for function in ["main", "run_module_cli"] {
            let text = body(function);
            for marker in ["OsStr::new(\"", "Some(\"", "arg == \""] {
                let mut rest = text;
                while let Some(at) = rest.find(marker) {
                    rest = &rest[at + marker.len()..];
                    let end = rest.find('"').unwrap();
                    found.insert(rest[..end].to_owned());
                    rest = &rest[end..];
                }
            }
        }
        let named: std::collections::BTreeSet<String> =
            NOT_SERVING.iter().map(|name| (*name).to_owned()).collect();
        assert_eq!(
            found, named,
            "a new entry point must be named as not serving, or serve through serve()"
        );
        // serve takes the lock before it opens either store.
        let serve = body("serve");
        let lock = serve
            .find("serving_lock::acquire")
            .expect("serve takes the lock");
        for open in ["open_context_db(", "Store::open("] {
            assert!(
                lock < serve.find(open).unwrap(),
                "{open} before the serving lock"
            );
        }
        assert_eq!(
            source
                .matches(concat!("serving_lock", "::acquire("))
                .count(),
            1
        );
    }

    /// A store with a chat being deleted whose fence lost a trigger, while
    /// another program holds its write lock: the fence can't be restored, so
    /// the start stops before it builds the module, rather than serve with a
    /// chat open to writes.
    #[test]
    fn the_module_does_not_serve_when_the_retire_fence_cannot_be_settled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        drop(ContextDb::create(&path).unwrap());
        let blocker = rusqlite::Connection::open(&path).unwrap();
        blocker
            .execute_batch(
                "INSERT INTO retire_chats (session, agent_id, state, state_at)
                     VALUES ('ses_retired', 'agent-1', 'deleting', 1);",
            )
            .unwrap();
        // The first settle restores the fence.
        ContextDb::open(&path)
            .unwrap()
            .settle_retire_fence()
            .unwrap();
        blocker
            .execute_batch("DROP TRIGGER retire_fence_tags; BEGIN IMMEDIATE;")
            .unwrap();
        let started = mc_module::start::start(
            ContextDb::open(&path).unwrap(),
            &path,
            false,
            |_, _| -> Module<SubcRunnerClient> { unreachable!("the module is never built") },
        );
        let error = started.err().expect("the start is refused");
        assert!(error.contains("could not be settled"), "{error}");
        blocker.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn store_refusal_quotes_the_message_and_keeps_controls_escaped() {
        let refusal = CliPathRefusal("store in C:\\work\\old\"dir\nrefused".into());
        #[cfg(windows)]
        let expected = r#""store in C:\work\old\"dir\nrefused""#;
        #[cfg(not(windows))]
        let expected = r#""store in C:\\work\\old\"dir\nrefused""#;
        assert_eq!(format!("{refusal:?}"), expected);
    }
}
