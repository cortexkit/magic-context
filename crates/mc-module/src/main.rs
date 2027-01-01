//! ck-mc: serve Magic Context's compaction provider over the subc daemon.
//!
//! `ck-mc move-in` instead moves one session that ran under the standalone
//! plugin to a runner, where ck-mc manages it (see `mc_module::move_in`): it
//! reads the request as JSON on standard input and prints the first view and
//! tag checkpoint for the runner's own move. Run it with ck-mc and the
//! session's host stopped.

#![forbid(unsafe_code)]

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;

use std::sync::Arc;

use cortexkit_cli_output::{errln, out, outln};
use mc_module::child_scopes::ChildScopes;
use mc_module::config::{Config, Loader};
use mc_module::context_db::ContextDb;
use mc_module::damaged_store::StartupError;
use mc_module::module::{build_dreamer_runtime, stop_dreamer_runtime, Module};
use mc_module::storage_paths::{context_db_path, store_path};
use mc_module::store::Store;
use mc_module::transport::{manifest_for, offline_manifest_for, Handler, SubcRunnerClient};

#[path = "cli/clean_local_model.rs"]
mod clean_local_model;
#[path = "cli/commands.rs"]
mod commands;
use commands::{Command, Kind};

const DEFAULT_MODULE_ID: &str = mc_module::MODULE_ID;
type CliResult = Result<ExitCode, Box<dyn Error + Send + Sync>>;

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

fn main() -> CliResult {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // Before any command starts a thread or a runtime (see
    // `mc_module::thread_protection`). Commands that only print run after it
    // too, so every path out of `main` starts from a protected thread.
    if let Err(error) = mc_module::thread_protection::protect_current_thread() {
        errln!("ck-mc: could not protect the main thread: {error}");
        return Ok(ExitCode::FAILURE);
    }
    let started = tokio::time::Instant::now();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    run_cli(&args, started)
}

fn run_cli(mut args: &[OsString], started: tokio::time::Instant) -> CliResult {
    let original_args = args;
    let mut command = Command::Root;
    while let Some((id, _)) = command.children().find(|(_, spec)| {
        matches!(spec.kind, Kind::Level | Kind::Delegate)
            && args.first().is_some_and(|arg| arg == spec.name)
    }) {
        command = id;
        args = &args[1..];
    }

    if command.spec().kind != Kind::Delegate {
        if args.iter().any(|arg| arg == "--help" || arg == "-h") {
            out!("{}", command.usage());
            return Ok(ExitCode::SUCCESS);
        }
        // The daemon can append launch arguments. Don't validate them, but
        // still run a probe if one is present, in the table's precedence order.
        let serving =
            command == Command::Root && args.iter().any(|arg| arg == Command::Serve.spec().name);
        if !serving && !command.spec().supports_json() && args.iter().any(|arg| arg == "--json") {
            errln!("--json is not supported by `{}`", command.path());
            errln!("Try `{} --help`.", command.path());
            return Ok(ExitCode::from(2));
        }
        if command == Command::Root {
            let probes = || {
                Command::Root
                    .children()
                    .filter(|(_, s)| s.kind == Kind::Probe)
            };
            if !serving {
                if let Some(unknown) = args
                    .iter()
                    .find(|arg| !probes().any(|(_, s)| *arg == s.name))
                {
                    return Ok(usage_error(command, unknown_argument(unknown)));
                }
            }
            command = probes()
                .find(|(id, spec)| {
                    // This probe is for linting, not a trailing launch argument.
                    (!serving || *id != Command::Manifest)
                        && args.iter().any(|arg| arg == spec.name)
                })
                .map_or(Command::Serve, |(id, _)| id);
        }
    }

    match command {
        Command::Root => unreachable!("root arguments resolve to a probe or serving mode"),
        Command::Restore => return mc_module::restore::cli(args),
        Command::Lab => {
            return Ok(usage_error(
                command,
                args.first().map_or_else(
                    || "expected a lab command".into(),
                    |arg| unknown_argument(arg),
                ),
            ))
        }
        Command::LabRun | Command::LabSummary => {
            let spec = match lab_spec(args) {
                Ok(spec) => spec,
                Err(error) => return Ok(usage_error(command, error)),
            };
            let id = if command == Command::LabRun {
                "dreamer_lab_run"
            } else {
                "summary_lab_run"
            };
            match lab_run(id, &spec) {
                Ok(folder) => write_result(&folder)?,
                Err(error) => {
                    errln!("ck-mc lab run: {error}");
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::LabHistory => {
            return Ok(mc_module::summary::history_lab::run(args.iter().cloned()))
        }
        Command::Rollback => {
            let (path, check) = match rollback_args(args.iter().cloned()) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            match rollback_context_113(path, check) {
                Ok(message) => {
                    outln!("{message}");
                }
                Err(message) => {
                    errln!("ck-mc rollback-context-113: {message}");
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback114 => {
            let (path, check, give_up_deleted) =
                match rollback_with_args(args.iter().cloned(), "--give-up-deleted-record") {
                    Ok(parsed) => parsed,
                    Err(error) => return Ok(usage_error(command, error)),
                };
            match rollback_context_114(path, check, give_up_deleted) {
                Ok(message) => {
                    outln!("{message}");
                }
                Err(message) => {
                    errln!("ck-mc rollback-context-114: {message}");
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback115 => {
            let (path, check, give_up_imports) =
                match rollback_with_args(args.iter().cloned(), "--give-up-imports") {
                    Ok(parsed) => parsed,
                    Err(error) => return Ok(usage_error(command, error)),
                };
            match rollback_context_115(path, check, give_up_imports) {
                Ok(message) => {
                    outln!("{message}");
                }
                Err(message) => {
                    errln!("ck-mc rollback-context-115: {message}");
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback116 => {
            let (path, check, give_up_keeper) =
                match rollback_with_args(args.iter().cloned(), "--give-up-keeper") {
                    Ok(parsed) => parsed,
                    Err(error) => return Ok(usage_error(command, error)),
                };
            use mc_module::context_db;
            let result = if check {
                context_db::check_rollback_context_116(&path, give_up_keeper)
            } else {
                context_db::rollback_context_116(&path, give_up_keeper)
            };
            match result {
                Ok(()) if check => outln!(
                    "{}: would downgrade schema 116 to 115 and drop keeper records",
                    path.display()
                ),
                Ok(()) => outln!(
                    "{}: downgraded schema 116 to 115; dropped keeper records",
                    path.display()
                ),
                Err(error) => {
                    errln!("ck-mc rollback-context-116: {}: {error}", path.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback117 => {
            let (path, check) = match rollback_args(args.iter().cloned()) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            use mc_module::context_db;
            let result = if check {
                context_db::check_rollback_context_117(&path)
            } else {
                context_db::rollback_context_117(&path)
            };
            match result {
                Ok(()) if check => {
                    outln!("{}: would downgrade schema 117 to 116", path.display())
                }
                Ok(()) => outln!("{}: downgraded schema 117 to 116", path.display()),
                Err(error) => {
                    errln!("ck-mc rollback-context-117: {}: {error}", path.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback118 => {
            let (path, check) = match rollback_args(args.iter().cloned()) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            use mc_module::context_db;
            let result = if check {
                context_db::check_rollback_context_118(&path)
            } else {
                context_db::rollback_context_118(&path)
            };
            match result {
                Ok(()) if check => {
                    outln!("{}: would downgrade schema 118 to 117", path.display())
                }
                Ok(()) => outln!("{}: downgraded schema 118 to 117", path.display()),
                Err(error) => {
                    errln!("ck-mc rollback-context-118: {}: {error}", path.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback119 => {
            let (path, check) = match rollback_args(args.iter().cloned()) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            use mc_module::context_db;
            let result = if check {
                context_db::check_rollback_context_119(&path)
            } else {
                context_db::rollback_context_119(&path)
            };
            match result {
                Ok(()) if check => {
                    outln!("{}: would downgrade schema 119 to 118", path.display())
                }
                Ok(()) => outln!("{}: downgraded schema 119 to 118", path.display()),
                Err(error) => {
                    errln!("ck-mc rollback-context-119: {}: {error}", path.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback120 => {
            let (path, check) = match rollback_args(args.iter().cloned()) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            use mc_module::context_db;
            let result = if check {
                context_db::check_rollback_context_120(&path)
            } else {
                context_db::rollback_context_120(&path)
            };
            match result {
                Ok(()) if check => {
                    outln!("{}: would downgrade schema 120 to 119", path.display())
                }
                Ok(()) => outln!("{}: downgraded schema 120 to 119", path.display()),
                Err(error) => {
                    errln!("ck-mc rollback-context-120: {}: {error}", path.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback121 => {
            let (path, check) = match rollback_args(args.iter().cloned()) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            use mc_module::context_db;
            let result = if check {
                context_db::check_rollback_context_121(&path)
            } else {
                context_db::rollback_context_121(&path)
            };
            match result {
                Ok(()) if check => {
                    outln!("{}: would downgrade schema 121 to 120", path.display())
                }
                Ok(()) => outln!("{}: downgraded schema 121 to 120", path.display()),
                Err(error) => {
                    errln!("ck-mc rollback-context-121: {}: {error}", path.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback122 => {
            let (path, check) = match rollback_args(args.iter().cloned()) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            use mc_module::context_db;
            let result = if check {
                context_db::check_rollback_context_122(&path)
            } else {
                context_db::rollback_context_122(&path)
            };
            match result {
                Ok(given_up) => {
                    let chats = given_up.chats;
                    if check {
                        outln!(
                            "{}: would downgrade schema 122 to 121 and forget the old memory and note numbers of {chats} chats",
                            path.display()
                        );
                    } else {
                        outln!(
                            "{}: downgraded schema 122 to 121; forgot the old memory and note numbers of {chats} chats",
                            path.display()
                        );
                    }
                    if given_up.damaged_summaries > 0 {
                        outln!(
                            "{} files in {} hold texts of damaged summaries. An older ck-mc doesn't delete them with their chat. Delete the folder yourself if you don't need them.",
                            given_up.damaged_summaries,
                            path.with_file_name("damaged-summaries").display()
                        );
                    }
                    if given_up.discards > 0 {
                        outln!(
                            "Backup and Restore still has {} copies of deleted chats, which an older ck-mc doesn't have deleted. Let this version run beside Backup and Restore for a few minutes before you go back, or accept that they stay.",
                            given_up.discards
                        );
                    }
                }
                Err(error) => {
                    errln!("ck-mc rollback-context-122: {}: {error}", path.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback123 => {
            let (path, check) = match rollback_args(args.iter().cloned()) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            use mc_module::context_db;
            let result = if check {
                context_db::check_rollback_context_123(&path)
            } else {
                context_db::rollback_context_123(&path)
            };
            match result {
                Ok(()) if check => {
                    outln!("{}: would downgrade schema 123 to 122", path.display())
                }
                Ok(()) => outln!("{}: downgraded schema 123 to 122", path.display()),
                Err(error) => {
                    errln!("ck-mc rollback-context-123: {}: {error}", path.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Rollback124 | Command::Rollback125 | Command::Rollback128 => {
            let (path, check) = match rollback_args(args.iter().cloned()) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            use mc_module::context_db;
            let (from, result) = if command == Command::Rollback128 {
                (
                    128,
                    if check {
                        context_db::check_rollback_context_128(&path)
                    } else {
                        context_db::rollback_context_128(&path)
                    },
                )
            } else if command == Command::Rollback125 {
                (
                    125,
                    if check {
                        context_db::check_rollback_context_125(&path)
                    } else {
                        context_db::rollback_context_125(&path)
                    },
                )
            } else {
                (
                    124,
                    if check {
                        context_db::check_rollback_context_124(&path)
                    } else {
                        context_db::rollback_context_124(&path)
                    },
                )
            };
            match result {
                Ok(()) if check => {
                    outln!(
                        "{}: would downgrade schema {from} to {}",
                        path.display(),
                        from - 1
                    )
                }
                Ok(()) => outln!(
                    "{}: downgraded schema {from} to {}",
                    path.display(),
                    from - 1
                ),
                Err(error) => {
                    errln!("ck-mc rollback-context-{from}: {}: {error}", path.display());
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Doctor | Command::DoctorManifest | Command::DoctorCheck | Command::DoctorFix => {
            return Ok(mc_module::doctor::run(&original_args[1..]))
        }
        Command::Packs => {
            return Ok(usage_error(
                command,
                args.first().map_or_else(
                    || "expected a packs command".into(),
                    |arg| unknown_argument(arg),
                ),
            ))
        }
        Command::PacksList => {
            let mut json = false;
            for arg in args {
                if arg != "--json" {
                    return Ok(usage_error(command, unknown_argument(arg)));
                }
                if std::mem::replace(&mut json, true) {
                    return Ok(usage_error(command, "repeated --json"));
                }
            }
            let packs = mc_module::memory_profile::bundled_pack_inventory();
            if json {
                write_result(&serde_json::to_string(&packs)?)?;
            } else {
                for pack in packs {
                    outln!(
                        "{} {} {} {} {} {}",
                        pack.name,
                        pack.version,
                        pack.role,
                        pack.manifest_sha256,
                        pack.file_count,
                        pack.total_bytes
                    );
                }
            }
        }
        Command::TagFloor => {
            let (harness, session) = match tag_floor_args(args) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            tag_floor(harness, session)?;
        }
        Command::CleanLocalModel => {
            let options = match clean_local_model::args(args) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(usage_error(command, error)),
            };
            match clean_local_model::run(&options) {
                Ok(outcome) => {
                    write_result(&outcome.text(&options))?;
                    if outcome.failed {
                        return Ok(ExitCode::FAILURE);
                    }
                }
                Err(error) => {
                    errln!("ck-mc clean-local-model: {error}");
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::PrintTemplates => {
            for line in mc_module::nudges::template_report() {
                write_result(&line)?;
            }
        }
        Command::Version => outln!("{}", mc_module::version_line()),
        Command::PrintFences => write_result(&format!(
            "{}={} sessions.db={}",
            mc_module::storage_paths::CONTEXT_DB,
            mc_module::context_db::SCHEMA_VERSION,
            mc_module::store::SCHEMA_VERSION
        ))?,
        Command::PrintStoreNeeds => write_result(&format!(
            "{}={} sessions.db={}",
            mc_module::storage_paths::CONTEXT_DB,
            mc_module::context_db::store_needed_version(),
            mc_module::store::store_needed_version()
        ))?,
        Command::PrintToolPins => {
            for line in mc_module::catalog::pin_report() {
                write_result(&line)?;
            }
        }
        Command::Causes => {
            write_all(mc_module::causes::published_list().to_json().as_bytes())?;
        }
        Command::Manifest => {
            let manifest = offline_manifest_for(
                &module_id_from_environment(),
                mc_module::agent_data::switch_from_environment(),
            );
            write_result(&serde_json::to_string(&manifest)?)?;
        }
        Command::Rekey => {
            let args = match args
                .iter()
                .map(|arg| {
                    arg.to_str()
                        .map(str::to_owned)
                        .ok_or_else(|| unknown_argument(arg))
                })
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(args) => args,
                Err(error) => return Ok(usage_error(command, error)),
            };
            let request = match mc_module::rekey::Request::parse(args) {
                Ok(request) => request,
                Err(error) => return Ok(usage_error(command, error)),
            };
            set_private_umask();
            rekey_runner(request)?;
        }
        Command::MoveIn => {
            if let Some(arg) = args.iter().find(|arg| *arg != "--json") {
                return Ok(usage_error(command, unknown_argument(arg)));
            }
            return move_in();
        }
        Command::Serve => {
            return run_logged(|| {
                run_module(started)?;
                Ok(ExitCode::SUCCESS)
            });
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// One line that another program reads. Unlike help or a report, it is an error
/// when nobody took it.
fn write_result(line: &str) -> Result<(), Box<dyn Error + Send + Sync>> {
    write_all(format!("{line}\n").as_bytes())
}

fn write_all(bytes: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
    cortexkit_cli_output::write_all(bytes)
        .map_err(|error| format!("the output could not be written: {error}").into())
}

fn usage_error(command: Command, message: impl fmt::Display) -> ExitCode {
    let path = command.path();
    errln!("{path}: {message}");
    errln!("Try `{path} --help`.");
    ExitCode::from(command.spec().usage_exit)
}

fn unknown_argument(arg: &OsStr) -> String {
    format!("unknown argument {:?}", arg.to_string_lossy())
}

fn rollback_args(args: impl IntoIterator<Item = OsString>) -> Result<(PathBuf, bool), String> {
    let mut args = args.into_iter();
    let mut path = None;
    let mut check = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--db") if path.is_none() => {
                let value = args
                    .next()
                    .filter(|value| {
                        !value.is_empty() && !value.as_encoded_bytes().starts_with(b"-")
                    })
                    .ok_or("--db needs a path")?;
                path = Some(PathBuf::from(value));
            }
            Some("--check") if !check => check = true,
            Some("--db" | "--check") => return Err(format!("repeated {}", arg.to_string_lossy())),
            _ => return Err(unknown_argument(&arg)),
        }
    }
    Ok((path.ok_or("missing --db")?, check))
}

fn rollback_context_113(path: PathBuf, check: bool) -> Result<String, String> {
    use mc_module::context_db;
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

/// A rollback with an explicit data-loss flag accepts it at most once,
/// anywhere among the shared `--db PATH` and `--check` options.
fn rollback_with_args(
    args: impl IntoIterator<Item = OsString>,
    loss_flag: &str,
) -> Result<(PathBuf, bool, bool), String> {
    let mut give_up_data = false;
    let mut rest = Vec::new();
    for arg in args {
        if arg == loss_flag {
            if give_up_data {
                return Err(format!("repeated {loss_flag}"));
            }
            give_up_data = true;
        } else {
            rest.push(arg);
        }
    }
    let (path, check) = rollback_args(rest)?;
    Ok((path, check, give_up_data))
}

fn rollback_context_114(
    path: PathBuf,
    check: bool,
    give_up_deleted: bool,
) -> Result<String, String> {
    use mc_module::context_db;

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

fn rollback_context_115(
    path: PathBuf,
    check: bool,
    give_up_imports: bool,
) -> Result<String, String> {
    use mc_module::context_db;

    if check {
        context_db::check_rollback_context_115_with(&path, give_up_imports)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(format!(
            "{}: would downgrade schema 115 to 114 and drop import bookkeeping",
            path.display()
        ))
    } else {
        context_db::rollback_context_115_with(&path, give_up_imports)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(format!(
            "{}: downgraded schema 115 to 114; dropped import bookkeeping",
            path.display()
        ))
    }
}

fn set_private_umask() {
    #[cfg(unix)]
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
}

fn run_logged(run: impl FnOnce() -> CliResult) -> CliResult {
    set_private_umask();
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
    run()
}

fn run_module(started: tokio::time::Instant) -> Result<(), Box<dyn Error + Send + Sync>> {
    let module = tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(mc_module::thread_protection::RUNTIME_THREAD_STACK)
        .on_thread_start(mc_module::thread_protection::runtime_thread_start)
        .enable_all()
        .build()?;
    let dreamer = build_dreamer_runtime()?;
    let result = module.block_on(serve(dreamer.handle(), started));
    // Stop maintenance while the runtime that owns its lease watches and
    // transport is still alive. Unfinished runs are recovered on startup.
    stop_dreamer_runtime(dreamer);
    // A walk through the whole store (the word index of old summaries, say)
    // can go on for minutes. It commits its place with every step, so the
    // next start goes on from there, and this stop needn't wait for its end.
    module.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

fn lab_spec(args: &[OsString]) -> Result<PathBuf, String> {
    if let Some(flag) = args
        .iter()
        .find(|arg| arg.as_encoded_bytes().starts_with(b"-"))
    {
        return Err(unknown_argument(flag));
    }
    let [spec] = args else {
        return Err("expected one absolute spec path".into());
    };
    let spec = PathBuf::from(spec);
    if !spec.is_absolute() {
        return Err("spec path must be absolute".into());
    }
    Ok(spec)
}

fn lab_run(command: &str, spec: &std::path::Path) -> Result<String, String> {
    use mc_module::transport::EstablishedRefusal;
    use serde_json::json;
    use subc_client_rs::{CallOptions, ConsumerOptions, SubcConsumer};
    use subc_protocol::{BindIdentity, RouteTarget};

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

fn module_id_from_environment() -> String {
    std::env::var(subc_protocol::SUBC_MODULE_ID_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MODULE_ID.to_owned())
}

async fn serve(
    dreamer: &tokio::runtime::Handle,
    started: tokio::time::Instant,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let connection_file = subc_arg().ok_or("missing --subc <connection-file>")?;
    let module_id = module_id_from_environment();
    let context_path = context_db_path().map_err(CliPathRefusal)?;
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
    let consumer = mc_module::transport::SharedConsumer::to(connection_file.clone());
    let pending = mc_module::restore::pending(&context_path, &module_id).map_err(CliPathRefusal)?;
    let (stores, settings, agent_data, early) = if let Some(pending) = pending {
        #[cfg(feature = "managed-settings")]
        let settings = managed_settings(
            &context_path,
            mc_module::restore::installed_task_kinds(&context_path),
        );
        #[cfg(not(feature = "managed-settings"))]
        let settings = None;
        #[cfg(feature = "managed-settings")]
        let stand_in = mc_module::restore::StandIn::declaring(settings.config_declaration());
        #[cfg(not(feature = "managed-settings"))]
        let stand_in = mc_module::restore::StandIn::default();
        let agent_data = mc_module::agent_data::switch_from_environment();
        let mut manifest = manifest_for(&module_id, agent_data);
        manifest.ready = Some(false);
        let (handle, serve) =
            subc_client_rs::serve_with_handle(&connection_file, manifest, stand_in.clone()).await?;
        // The reader must run while the stores are being brought back, not
        // after set_ready: it receives health checks and the readiness ACK.
        let serve = tokio::spawn(serve);
        let service = consumer.clone();
        let confirmed = mc_module::restore::ask(pending.handoff(), &module_id, |run, limit| {
            let service = service.clone();
            async move { service.restore_run(run, limit).await }
        })
        .await;
        let stop = stand_in.clone();
        let connection = handle.clone();
        let context = context_path.clone();
        let stores = tokio::task::spawn_blocking(move || {
            pending.finish(&context, confirmed, || {
                stop.stopping() || connection.is_closed()
            })
        })
        .await?;
        #[cfg(feature = "managed-settings")]
        let settings = Some(settings);
        (
            stores,
            settings,
            agent_data,
            Some((stand_in, handle, serve)),
        )
    } else {
        (
            mc_module::restore::open(&context_path),
            None,
            mc_module::agent_data::switch_from_environment(),
            None,
        )
    };
    let startup = || {
        let (db, store) = stores?;
        #[cfg(feature = "managed-settings")]
        let settings = match settings {
            Some(settings) => Some(settings),
            None => Some(managed_settings(
                &context_path,
                db.with_connection(|conn| {
                    mc_module::memory_profile::task_kinds::checked_installed_kinds(conn)
                }),
            )),
        };
        // Moves are enforced in every build: the journal is read before any
        // session is served, so a session a move holds is refused from the
        // first request on. Serving new moves is a separate switch.
        let child_scopes = Arc::new(ChildScopes::open_for_start(
            module_id.clone(),
            &context_path,
        )?);
        let client =
            SubcRunnerClient::over(consumer, Arc::clone(&child_scopes)).on_current_runtime();
        let run_end_waits = client.run_end_waits();
        // The replica task reaches ck-bus and the vault over the same
        // connection to the daemon.
        let replica_consumer = client.shared_consumer();
        // API keys the user's file names as `{vault:<credential id>}` are read
        // from the vault over the client's own connection to the daemon.
        let vault = mc_module::vault::Vault::new(Arc::new(mc_module::transport::Claustrum::over(
            client.shared_consumer(),
        )));
        let spend = mc_module::spend::Reporter::default();
        let settings = settings.unwrap_or_else(Loader::from_environment);
        // Settle the write guard for chats being deleted, return facts held by
        // interrupted second turns to the backlog, read the move journal,
        // remove expired move snapshots and hold closed chats. Restart tests use the same
        // order; any startup error stops the module before it serves.
        let module = mc_module::start::start_for_serve(
            db,
            &context_path,
            agent_data,
            |db, journal| {
                if let Err(error) = mc_module::summary::mark_stretch_rewrites(
                    &db,
                    mc_module::summary::account_wait::now_ms(),
                ) {
                    tracing::error!(
                        %error,
                        "ck-mc: existing history texts were not marked for rewriting; module continues, rewriting is off until the next start"
                    );
                }
                if let Some(data_dir) = context_path.parent() {
                    let _ = mc_module::engram_catalog::write_catalog_at_startup(data_dir);
                }
                Module::with_journal_for_start(
                    client,
                    Config::Files(
                        settings
                            .with_vault(Arc::clone(&vault))
                            .with_spend_reporter(spend.clone()),
                    ),
                    db,
                    store,
                    journal,
                    agent_data,
                )
            },
        )?;
        Ok((
            module,
            child_scopes,
            vault,
            spend,
            replica_consumer,
            run_end_waits,
        ))
    };
    let (module, child_scopes, vault, spend, replica_consumer, run_end_waits) = match startup() {
        Ok(started) => started,
        Err(StartupError::Other(error)) => return Err(CliPathRefusal(error).into()),
        Err(StartupError::Damaged(damage, _)) => {
            tracing::error!(
                file = damage.store.name(),
                sign = %damage,
                "ck-mc: the database is damaged; the module refuses every call"
            );
            let sessions = store_path(&context_path).map_err(CliPathRefusal)?;
            let stores = (context_path, sessions);
            if let Some((stand_in, handle, serve)) = early {
                stand_in.report_damage(damage, stores);
                // While a module isn't ready, the daemon answers for it that
                // the caller should try again, which never helps here.
                handle.set_ready(true).await?;
                serve.await??;
            } else {
                serve_damaged(&connection_file, stores, &module_id, agent_data, damage).await?;
            }
            return Ok(());
        }
    };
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
    // exists is refused. On ordinary startup requests wait unread until
    // background work starts; on restore the daemon has not admitted binds.
    let handler = Handler::new(module.clone()).with_bus(Arc::clone(&bus));
    let app_move = handler.app_move_recovery();
    let (handle, serve, bringing_back) = match early {
        Some((stand_in, handle, serve)) => {
            stand_in.install(handler);
            (handle, None, Some(serve))
        }
        None => {
            let (handle, serve) = subc_client_rs::serve_with_handle(
                &connection_file,
                manifest_for(&module_id, agent_data),
                handler,
            )
            .await?;
            (handle, Some(serve), None)
        }
    };
    #[cfg(feature = "managed-settings")]
    if let Some(loader) = module.config().loader() {
        loader.link_fit_project_settings(handle.clone());
    }
    // Without managed settings the daemon has no schema of ck-mc to renew.
    let restarts = cfg!(feature = "managed-settings").then(|| handle.clone());
    // ck-mc's child scopes are published through its serving connection.
    child_scopes.install(handle.clone());
    // Registered, so the connection the vault reads go over can be bound.
    vault.start();
    let app_move = tokio::spawn(app_move);
    replica_consumer.start_spend_reports(spend, context_path);
    module.spawn_upkeep();
    module.spawn_quiet_carry_sweep();
    module.publish_docs_notices_with(mc_module::bus::DocsNotices::over(Arc::clone(&bus)));
    // Each child session ck-mc starts is attributed in mc.db, and the
    // fact goes out on the bus for Astrocyte.
    module.publish_attribution_with(mc_module::bus::AttributionEvents::over(Arc::clone(&bus)));
    module.spawn_memory_wakes(Arc::clone(&bus));
    // Memories travel to the user's other computers through the hub, in a
    // build with the memory-replica feature; the box id comes from the bus.
    let replica = module.spawn_replica(replica_consumer.clone(), Arc::clone(&bus));
    mc_module::bus::spawn_run_end_reader(Arc::clone(&bus), run_end_waits);
    module.spawn_dreamer(dreamer).await?;
    let routing_changes = module.spawn_routing_changes(Arc::clone(&bus));
    module.spawn_legacy_projects(replica_consumer);
    let pack_activation = module.spawn_memory_pack_activation(Arc::clone(&bus), restarts);
    let registry_watch = module.spawn_entorhinal_follow(Arc::clone(&bus));
    // An install a move started before a crash is finished in every build:
    // its sessions are refused until it is.
    module.spawn_move_recovery();
    let wrapups = module.clone();
    let wrapups = tokio::spawn(async move { wrapups.go_on_with_saved_wrapups().await });
    // A retired agent's chats are deleted here; the check follows
    // Entorhinal's agent-identity marker.
    let retire_watch = module.spawn_retire(Arc::clone(&bus));
    let project_removal = module.spawn_project_removal(Arc::clone(&bus));
    let side_chat_releases = module.spawn_side_chat_releases();
    let result: Result<(), Box<dyn Error + Send + Sync>> = async {
        if let Some(bringing_back) = bringing_back {
            handle.set_ready(true).await?;
            bringing_back.await??;
        } else {
            serve
                .expect("ordinary registration returned its serving future")
                .await?;
        }
        Ok(())
    }
    .await;
    app_move.abort();
    let _ = app_move.await;
    wrapups.abort();
    let _ = wrapups.await;
    routing_changes.abort();
    let _ = routing_changes.await;
    drop(registry_watch);
    drop(pack_activation);
    drop(retire_watch);
    if let Some(task) = side_chat_releases {
        task.abort();
        let _ = task.await;
    }
    if let Some((watch, task)) = project_removal {
        drop(watch);
        task.abort();
        let _ = task.await;
    }
    tokio::join!(bus.close_retiring(), async {
        if let Some(replica) = replica {
            replica.stop().await;
        }
        module.flush_app_snapshots().await;
    });
    result?;
    Ok(())
}

async fn serve_damaged(
    connection_file: &std::path::Path,
    stores: (std::path::PathBuf, std::path::PathBuf),
    module_id: &str,
    agent_data: bool,
    damage: mc_module::damaged_store::Damage,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    #[cfg(feature = "managed-settings")]
    let stand_in = mc_module::restore::StandIn::declaring(
        managed_settings(&stores.0, None).config_declaration(),
    );
    #[cfg(not(feature = "managed-settings"))]
    let stand_in = mc_module::restore::StandIn::default();
    stand_in.report_damage(damage, stores);
    // Ready, so that callers get this module's own refusal and its reason
    // instead of the daemon's "try again".
    let manifest = manifest_for(module_id, agent_data);
    let (_handle, serve) =
        subc_client_rs::serve_with_handle(connection_file, manifest, stand_in).await?;
    serve.await?;
    Ok(())
}

#[cfg(feature = "managed-settings")]
fn managed_settings(
    context: &std::path::Path,
    kinds: Option<std::collections::BTreeSet<String>>,
) -> Loader {
    // The daemon takes the schema once per connection. Name the installed
    // packs' tasks before conversion: it removes settings for other tasks.
    if let Some(kinds) = &kinds {
        if !mc_module::config::install_task_kinds(kinds.clone()) {
            tracing::warn!("ck-mc: the settings schema was built before the installed task kinds were read; it lists the bundled packs' tasks");
        }
    }
    Loader::from_environment().start_managed_with_task_inventory(&data_dir(context), kinds)
}

fn move_in() -> CliResult {
    let context_path = context_db_path()?;
    // A move installs a head into the store its summaries already live in;
    // a machine without one has nothing to move into.
    if !context_path.exists() {
        return Err(MISSING_STORE.into());
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::stdin().lock(), &mut bytes)?;
    let request = mc_module::move_in::MoveList::from_slice(&bytes)?;
    // An invalid body needs neither a command log nor an open store.
    run_logged(|| {
        if let Err(error) = move_in_list_request(context_path, request) {
            if let Some(incomplete) = error.downcast_ref::<IncompleteMove>() {
                errln!(
                    "{}",
                    serde_json::json!({"code":"move_incomplete", "message":incomplete.0, "detail":{"rerun":true}})
                );
                return Ok(ExitCode::FAILURE);
            }
            return Err(error);
        }
        Ok(ExitCode::SUCCESS)
    })
}

#[cfg(test)]
thread_local! {
    static AFTER_HOST_IMPORT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn move_in_request(
    context_path: PathBuf,
    request: mc_module::move_in::MoveRequest,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    move_in_list_request(context_path, request.into())
}

fn move_in_list_request(
    context_path: PathBuf,
    request: mc_module::move_in::MoveList,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    request.check_runner_move_name()?;
    // A standalone-host import does not publish provisional mover fences.
    // Exclude the serving process before opening either store and until the
    // import's final fence is committed.
    let _serving = if !request.source_runner_entries {
        Some(mc_module::serving_lock::try_acquire(&context_path)?)
    } else {
        None
    };
    let (db, store) = if request.translates_ids() {
        let db = ContextDb::open_for_move(&context_path)?;
        let store = Store::open_for_move(&store_path(&context_path).map_err(CliPathRefusal)?)?;
        (db, store)
    } else {
        let db = ContextDb::open(&context_path)?;
        let store = Store::open(&store_path(&context_path).map_err(CliPathRefusal)?)?;
        (db, store)
    };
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
    let moved = mc_module::move_in::move_in_list(db, &store, &Config::Files(settings), &request)
        .map_err(|error| -> Box<dyn Error + Send + Sync> {
            match error.strip_prefix(mc_module::move_in::MOVE_INCOMPLETE) {
                Some(message) => Box::new(IncompleteMove(message.trim_start().into())),
                None => error.into(),
            }
        })?;
    #[cfg(test)]
    if !request.source_runner_entries {
        if let Some(hook) = AFTER_HOST_IMPORT.with_borrow_mut(Option::take) {
            hook();
        }
    }
    write_result(&serde_json::to_string(&moved)?)?;
    Ok(())
}

/// ck-mc's data folder, where `mc.db` lives.
#[cfg(feature = "managed-settings")]
fn data_dir(context_path: &std::path::Path) -> PathBuf {
    context_path
        .parent()
        .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf)
}

fn rekey_runner(request: mc_module::rekey::Request) -> Result<(), Box<dyn Error + Send + Sync>> {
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
    write_result(&serde_json::to_string(&summary)?)?;
    Ok(())
}

fn tag_floor_args(args: &[OsString]) -> Result<(&str, &str), String> {
    let (mut harness, mut session) = (None, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let slot = match arg.to_str() {
            Some("--harness") => &mut harness,
            Some("--session") => &mut session,
            Some("--json") => continue,
            _ => return Err(unknown_argument(arg)),
        };
        let value = args
            .next()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty() && !value.starts_with('-'))
            .ok_or_else(|| format!("{} needs a value", arg.to_string_lossy()))?;
        if slot.replace(value).is_some() {
            return Err(format!("repeated {}", arg.to_string_lossy()));
        }
    }
    Ok((
        harness.ok_or("missing --harness")?,
        session.ok_or("missing --session")?,
    ))
}

fn tag_floor(harness: &str, session: &str) -> Result<(), Box<dyn Error + Send + Sync>> {
    let path = context_db_path()?;
    if !path.try_exists()? {
        return Err(MISSING_STORE.into());
    }
    // ContextDb startup writes to the module store. Move preparation needs
    // this read without module startup or opening sessions.db.
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    use mc_module::storage_name::{storage_of, store_has_names, StorageName};
    let name = if store_has_names(&conn)? {
        storage_of(&conn, harness, session)?
    } else {
        Some(StorageName::own(harness, session))
    };
    let (tag_floor, tags) = match &name {
        Some(name) => mc_module::move_in::tag_floor(&conn, name.harness(), name.session())?,
        // The chat went on under another name and took its tags along.
        None => (0, 0),
    };
    write_result(
        &serde_json::json!({"harness": harness, "session": session, "tag_floor": tag_floor, "tags": tags})
            .to_string(),
    )
}

/// The refusal of a command that needs an existing store.
const MISSING_STORE: &str =
    "Magic Context has no mc.db. Start ck-mc once on this build before running this command.";

fn subc_arg() -> Option<PathBuf> {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == Command::Serve.spec().name {
            return args.next().map(PathBuf::from);
        }
    }
    None
}

#[cfg(test)]
mod rollback_tests {
    use super::*;

    fn rollback(args: impl IntoIterator<Item = OsString>) -> Result<String, String> {
        let (path, check) = rollback_args(args)?;
        rollback_context_113(path, check)
    }

    fn rollback_114(args: impl IntoIterator<Item = OsString>) -> Result<String, String> {
        let (path, check, give_up_deleted) = rollback_with_args(args, "--give-up-deleted-record")?;
        rollback_context_114(path, check, give_up_deleted)
    }

    #[test]
    fn rollback_help_explains_frozen_history_and_app_attribution() {
        let output = Command::Rollback.usage();
        assert!(output.contains("older build can still replay"), "{output}");
        assert!(output.contains("next full rebuild"), "{output}");
        assert!(output.contains("apps cannot name"), "{output}");
    }

    #[test]
    fn rollback_check_on_114_then_113_does_not_change_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        drop(ContextDb::create(&path).unwrap());
        mc_module::context_db::rewind_126_for_tests(&path);
        mc_module::context_db::rollback_context_125(&path).unwrap();
        mc_module::context_db::rollback_context_124(&path).unwrap();
        mc_module::context_db::rollback_context_123(&path).unwrap();
        mc_module::context_db::rollback_context_122(&path).unwrap();
        mc_module::context_db::rollback_context_121(&path).unwrap();
        mc_module::context_db::rollback_context_120(&path).unwrap();
        mc_module::context_db::rollback_context_119(&path).unwrap();
        mc_module::context_db::rollback_context_118(&path).unwrap();
        mc_module::context_db::rollback_context_117(&path).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(include_str!(
                "../tests/fixtures/context-114-from-current.sql"
            ))
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let db = || ["--db".into(), path.clone().into_os_string()];

        let output = rollback_114(db().into_iter().chain(["--check".into()])).unwrap();
        assert!(
            output.contains("would downgrade schema 114 to 113"),
            "{output}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let error = rollback(db().into_iter().chain(["--check".into()])).unwrap_err();
        assert!(error.contains("found 114"), "{error}");

        let output = rollback_114(db()).unwrap();
        assert!(
            output.contains("downgraded schema 114 to 113; dropped 0 session_agent rows"),
            "{output}"
        );
        let error = rollback_114(db().into_iter().chain(["--check".into()])).unwrap_err();
        assert!(error.contains("found 113"), "{error}");
        let before = std::fs::read(&path).unwrap();
        let output = rollback(db().into_iter().chain(["--check".into()])).unwrap();
        assert!(
            output.contains("would downgrade schema 113 to 112"),
            "{output}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let output = rollback(db()).unwrap();
        assert!(
            output.contains("downgraded schema 113 to 112; dropped 0 history_stretches rows"),
            "{output}"
        );
        let error = rollback(db().into_iter().chain(["--check".into()])).unwrap_err();
        assert!(error.contains("found 112"), "{error}");
    }

    #[test]
    fn rollback_check_refuses_a_missing_file_without_creating_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.db");
        let error = rollback([
            "--db".into(),
            path.clone().into_os_string(),
            "--check".into(),
        ])
        .unwrap_err();
        assert!(error.contains("missing.db"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn rollback_without_db_names_the_missing_option() {
        assert_eq!(rollback([]).unwrap_err(), "missing --db");
    }

    #[test]
    fn rollback_114_without_db_names_the_missing_option_and_its_help_orders_it_first() {
        assert_eq!(rollback_114([]).unwrap_err(), "missing --db");
        assert_eq!(
            rollback_114([
                "--give-up-deleted-record".into(),
                "--give-up-deleted-record".into()
            ])
            .unwrap_err(),
            "repeated --give-up-deleted-record"
        );
        let usage = Command::Rollback114.usage();
        assert!(
            usage.contains("Usage: ck-mc rollback-context-114 --db PATH"),
            "{usage}"
        );
        assert!(usage.contains("before rollback-context-113"), "{usage}");
        assert!(usage.contains("  --give-up-deleted-record  "), "{usage}");
    }
}

#[cfg(test)]
mod main_host_import_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn lab_requires_a_spec_and_lists_both_daemon_backed_verbs() {
        assert_eq!(
            super::lab_spec(&[]).unwrap_err(),
            "expected one absolute spec path"
        );
        let usage = super::Command::Lab.usage();
        assert!(usage.lines().any(|line| line.starts_with("  run  ")));
        assert!(usage.lines().any(|line| line.starts_with("  summary  ")));
    }
    use super::CliPathRefusal;
    use super::{ContextDb, Module, SubcRunnerClient};

    /// Every way into `ck-mc` that does not serve is named here; anything
    /// else reaches `serve`, which takes the serving lock before it opens
    /// either store. Every way in is a row of the command table, and the
    /// table's dispatch is an exhaustive match, so a new row fails this test
    /// until it is named as not serving, or serves through `serve`.
    #[test]
    fn serve_takes_the_serving_lock_before_opening_either_store() {
        const NOT_SERVING: &[&str] = &[
            "lab",
            // `lab run`, `lab summary` and `lab history`
            "run",
            "summary",
            "history",
            "rollback-context-118",
            "rollback-context-119",
            "rollback-context-120",
            "rollback-context-121",
            "rollback-context-122",
            "rollback-context-123",
            "rollback-context-124",
            "rollback-context-125",
            "rollback-context-128",
            "rollback-context-117",
            "rollback-context-116",
            "rollback-context-115",
            "rollback-context-114",
            "rollback-context-113",
            "doctor",
            // `doctor manifest`, `doctor check` and `doctor fix`
            "manifest",
            "check",
            "fix",
            "packs",
            "list",
            "tag-floor",
            "--print-templates",
            "--version",
            "--print-fences",
            "--print-store-needs",
            "--print-tool-pins",
            "--causes",
            "--manifest",
            "rekey-runner",
            "move-in",
            "restore",
            "clean-local-model",
        ];
        let found: std::collections::BTreeSet<String> = super::commands::COMMANDS
            .iter()
            .filter(|(id, _)| !matches!(id, super::Command::Root | super::Command::Serve))
            .map(|(_, spec)| spec.name.to_owned())
            .collect();
        let named: std::collections::BTreeSet<String> =
            NOT_SERVING.iter().map(|name| (*name).to_owned()).collect();
        assert_eq!(
            found, named,
            "a new entry point must be named as not serving, or serve through serve()"
        );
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
        // Only the table's serving row reaches serve: the dispatch calls
        // run_module once, in that row's arm, and only run_module calls serve.
        let dispatch = body("run_cli");
        let run_module = concat!("run_module", "(");
        assert_eq!(dispatch.matches(run_module).count(), 1);
        let arm = dispatch
            .find("Command::Serve =>")
            .expect("the dispatch has a serving arm");
        let call = dispatch.find(run_module).unwrap();
        assert!(arm < call && !dispatch[arm + 1..call].contains("Command::"));
        // The definition and the one call above.
        assert_eq!(source.matches(run_module).count(), 2);
        let serve_call = concat!("serve", "(dreamer");
        assert_eq!(source.matches(serve_call).count(), 1);
        assert!(body("run_module").contains(serve_call));
        // Both startup paths must check the handoff under the serving lock.
        let serve = body("serve");
        let lock = serve
            .find("serving_lock::acquire")
            .expect("serve takes the lock");
        let open = serve
            .find("restore::open(")
            .expect("serve opens both stores");
        let pending = serve.find("restore::pending(").unwrap();
        let finish = serve.find("pending.finish(").unwrap();
        assert!(lock < pending && pending < open && pending < finish);
        for direct_open in ["context_store_startup::open(", "Store::open("] {
            assert!(
                !serve.contains(direct_open),
                "{direct_open} bypasses restore validation"
            );
        }
        assert_eq!(
            source
                .matches(concat!("serving_lock", "::acquire("))
                .count(),
            1
        );
    }

    #[test]
    fn pending_restore_registers_not_ready_before_open_and_ordinary_start_does_not() {
        let source = include_str!("main.rs").replace("\r\n", "\n");
        let serve = source.split_once("async fn serve(").unwrap().1;
        let serve = serve.split_once("\n}\n").unwrap().0;
        let ordered = |steps: &[&str]| {
            let mut rest = serve;
            for step in steps {
                rest = rest
                    .split_once(step)
                    .unwrap_or_else(|| panic!("missing or out of order: {step}"))
                    .1;
            }
        };
        ordered(&[
            "restore::pending(",
            "if let Some(pending) = pending",
            "manifest.ready = Some(false)",
            "subc_client_rs::serve_with_handle(",
            "tokio::spawn(serve)",
            "spawn_blocking(",
            "pending.finish(",
            "} else {",
            "restore::open(",
            "start::start_for_serve(",
            "match early",
            "stand_in.install(handler)",
            "None => {",
            "subc_client_rs::serve_with_handle(",
            "module.spawn_upkeep()",
            "handle.set_ready(true)",
        ]);
        assert_eq!(serve.matches(".ready = Some(false)").count(), 1);
        // The second one stands where the brought back database is damaged.
        assert_eq!(serve.matches(".set_ready(true)").count(), 2);
    }

    /// A store with a chat being deleted whose fence lost a trigger, while
    /// another program holds its write lock: the fence can't be restored, so
    /// the start stops before it builds the module, rather than serve with a
    /// chat open to writes.
    #[test]
    fn the_module_does_not_serve_when_the_retire_fence_cannot_be_settled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        drop(ContextDb::create(&path).unwrap());
        let blocker = rusqlite::Connection::open(&path).unwrap();
        blocker
            .execute_batch(
                "INSERT INTO retire_chats (session, agent_id, state, state_at)
                     VALUES ('ses_retired', 'agent-1', 'deleting', 1);",
            )
            .unwrap();
        // The first settle restores the fence.
        mc_module::settle_retire_fence(&ContextDb::open(&path).unwrap()).unwrap();
        blocker
            .execute_batch("DROP TRIGGER retire_fence_tags; BEGIN IMMEDIATE;")
            .unwrap();
        let started = mc_module::start::start_with_busy_limit(
            ContextDb::open(&path).unwrap(),
            &path,
            false,
            |_, _| -> Module<SubcRunnerClient> { unreachable!("the module is never built") },
            std::time::Duration::from_millis(100),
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
