//! Offline history replay. This entry point never starts the module.

use std::ffi::{OsStr, OsString};
use std::process::ExitCode;

#[cfg(unix)]
mod dates;
#[cfg(unix)]
mod files;
#[cfg(unix)]
mod replay;

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::path::PathBuf;

const HELP: &str =
    "Usage: ck-mc lab history --store DIR --session ID --harness H --model PROVIDER/MODEL \
--budget N [--budget N ...] --out DIR [--texts FILE] [--export-inputs] [--runner R]\n\
Replay history offline on Unix (macOS or Linux). Pass a quiescent copy of context.db and, \
optionally, sessions.db, with their SQLite sidecars. The output directory must not exist.";

/// Handle `ck-mc lab history` before the daemon-backed lab command or module startup.
pub fn run(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let args: Vec<_> = args.into_iter().collect();
    if let [help] = args.as_slice() {
        if help == OsStr::new("--help") || help == OsStr::new("-h") {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
    }
    run_platform(args)
}

#[cfg(unix)]
fn run_platform(args: Vec<OsString>) -> ExitCode {
    invoke(
        args,
        || {
            let data = cortexkit_paths::cortexkit_data_dir()
                .map_err(|e| format!("cannot resolve the live data folder: {e}"))?;
            let config = cortexkit_paths::cortexkit_config_dir()
                .map_err(|e| format!("cannot resolve the live config folder: {e}"))?;
            Ok(vec![data, config])
        },
        std::io::stdout().lock(),
        std::io::stderr().lock(),
    )
}

#[cfg(not(unix))]
fn run_platform(_args: Vec<OsString>) -> ExitCode {
    refuse_platform(&mut std::io::stderr().lock())
}

#[cfg(any(not(unix), test))]
fn refuse_platform(stderr: &mut impl std::io::Write) -> ExitCode {
    let _ = writeln!(stderr, "ck-mc lab history is available only on Unix, where it can verify store files without following links.");
    ExitCode::FAILURE
}

#[cfg(unix)]
fn invoke(
    args: impl IntoIterator<Item = OsString>,
    roots: impl FnOnce() -> Result<Vec<PathBuf>, String>,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> ExitCode {
    let result = (|| {
        let args = Args::parse(args)?;
        let paths = files::Paths::check(&args.store, &args.out, args.texts.as_deref(), roots()?)?;
        let out = paths.create_output()?;
        let result = replay::run(&args, &paths, &out);
        let manifest = match &result {
            Ok(_) => serde_json::json!({"status": "complete"}),
            Err(error) => serde_json::json!({"status": "error", "error": error}),
        };
        // Report the output folder even for a partial run. Write the manifest
        // only after every other artifact has been closed.
        let written = replay::write_json(&out, "run.json", &manifest);
        let _ = writeln!(stdout, "{}", out.path.display());
        if let Ok(Some(cleared)) = &result {
            let _ = writeln!(stdout, "Copied texts cleared: {cleared}");
        }
        match (result, written) {
            (Err(error), Err(manifest)) => {
                Err(format!("{error}; could not write run.json: {manifest}"))
            }
            (Err(error), _) | (_, Err(error)) => Err(error),
            _ => Ok(()),
        }
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(stderr, "ck-mc lab history: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(unix)]
struct Args {
    store: PathBuf,
    session: String,
    harness: String,
    model: String,
    budgets: Vec<u64>,
    out: PathBuf,
    texts: Option<PathBuf>,
    export_inputs: bool,
    runner: Option<String>,
}

#[cfg(unix)]
impl Args {
    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut args = args.into_iter();
        let (mut store, mut session, mut harness, mut model, mut out, mut texts, mut runner) =
            (None, None, None, None, None, None, None);
        let mut budgets = Vec::new();
        let mut export_inputs = false;
        while let Some(flag) = args.next() {
            if flag == OsStr::new("--export-inputs") && !export_inputs {
                export_inputs = true;
                continue;
            }
            let mut value = || {
                args.next()
                    .filter(|value| {
                        !value.is_empty() && !value.as_encoded_bytes().starts_with(b"-")
                    })
                    .ok_or(HELP.to_owned())
            };
            let mut text = || value()?.into_string().map_err(|_| HELP.to_owned());
            match flag.to_str() {
                Some("--store") if store.is_none() => store = Some(PathBuf::from(value()?)),
                Some("--out") if out.is_none() => out = Some(PathBuf::from(value()?)),
                Some("--texts") if texts.is_none() => texts = Some(PathBuf::from(value()?)),
                Some("--session") if session.is_none() => session = Some(text()?),
                Some("--harness") if harness.is_none() => harness = Some(text()?),
                Some("--runner") if runner.is_none() => runner = Some(text()?),
                Some("--model") if model.is_none() => {
                    let key = text()?;
                    if !key
                        .split_once('/')
                        .is_some_and(|(provider, model)| !provider.is_empty() && !model.is_empty())
                        || key.chars().any(|c| c.is_whitespace() || c.is_control())
                    {
                        return Err("--model must be PROVIDER/MODEL".into());
                    }
                    model = Some(key);
                }
                Some("--budget") => {
                    let budget = text()?
                        .parse::<u64>()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or("--budget must be a positive integer")?;
                    // Identical budgets have the same artifact names and bytes.
                    if !budgets.contains(&budget) {
                        budgets.push(budget);
                    }
                }
                _ => return Err(HELP.into()),
            }
        }
        if budgets.is_empty() {
            return Err(HELP.into());
        }
        Ok(Self {
            store: store.ok_or(HELP)?,
            session: session.ok_or(HELP)?,
            harness: harness.ok_or(HELP)?,
            model: model.ok_or(HELP)?,
            budgets,
            out: out.ok_or(HELP)?,
            texts,
            export_inputs,
            runner,
        })
    }
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
#[test]
fn unsupported_platform_refuses_without_starting_replay() {
    let mut stderr = Vec::new();
    assert_eq!(refuse_platform(&mut stderr), ExitCode::FAILURE);
    assert_eq!(String::from_utf8(stderr).unwrap(), "ck-mc lab history is available only on Unix, where it can verify store files without following links.\n");
}
