//! `ck-mc clean-local-model`: remove the search model that the old plugin
//! downloaded for itself. The module never reads that folder, and the old
//! plugin downloads the model again if somebody goes back to it.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// The old plugin's folder for downloaded models, beside its `context.db`.
const MODELS: &str = "models";
/// A folder of models that a removal has already taken over: this and the
/// removing process's id.
const REMOVING: &str = "models.removing-";

/// Whether a removal can have given a folder this name. Anything else with
/// the same beginning is somebody's own, a copy for example.
fn half_removed(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(REMOVING))
        .is_some_and(|id| {
            id.parse::<u32>()
                .is_ok_and(|parsed| parsed.to_string() == id)
        })
}

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    yes: bool,
    json: bool,
}

pub fn args(args: &[OsString]) -> Result<Args, String> {
    let mut parsed = Args {
        yes: false,
        json: false,
    };
    for arg in args {
        let slot = match arg.to_str() {
            Some("--yes") => &mut parsed.yes,
            Some("--json") => &mut parsed.json,
            _ => return Err(super::unknown_argument(arg)),
        };
        if std::mem::replace(slot, true) {
            return Err(format!("repeated {}", arg.to_string_lossy()));
        }
    }
    Ok(parsed)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    dry_run: bool,
    /// The bytes of the model that is gone, or that `--yes` would remove.
    model: Option<u64>,
    kept: Option<String>,
    /// The old plugin's store and its bytes. This command never removes it:
    /// it holds what no move or import has brought over.
    database: Option<(PathBuf, u64)>,
    /// Something should have gone and is still there.
    pub failed: bool,
}

impl Outcome {
    pub fn text(&self, args: &Args) -> String {
        if args.json {
            return self.json().to_string();
        }
        let mut lines = Vec::new();
        if let Some(bytes) = self.model {
            let megabytes = bytes.div_ceil(1_000_000);
            lines.push(if self.dry_run {
                format!("Would remove Legacy Magic Context's search model ({megabytes} MB). Add --yes to remove it.")
            } else {
                format!("Removed Legacy Magic Context's search model ({megabytes} MB).")
            });
        }
        if let Some(reason) = &self.kept {
            lines.push(format!(
                "Kept Legacy Magic Context's search model: {reason}"
            ));
        }
        if lines.is_empty() {
            lines.push("There is no search model of Legacy Magic Context here.".to_owned());
        }
        lines.join("\n")
    }

    fn json(&self) -> Value {
        json!({
            "dry_run": self.dry_run,
            "removed": self.model.iter().map(|bytes| json!({"what": "model", "bytes": bytes})).collect::<Vec<_>>(),
            "kept": self.kept.iter().map(|reason| json!({"what": "model", "reason": reason})).collect::<Vec<_>>(),
            "freed_bytes": if self.dry_run { 0 } else { self.model.unwrap_or(0) },
            "old_database": self.database.as_ref().map(|(path, bytes)| json!({"path": path, "bytes": bytes})),
        })
    }
}

pub fn run(args: &Args) -> Result<Outcome, String> {
    let folder = mc_module::storage_paths::old_plugin_dir()?;
    let failed = |error| format!("{}: {error}", folder.display());
    let mut outcome = clean(&folder, args.yes).map_err(failed)?;
    outcome.database =
        database(&folder.join(mc_module::storage_paths::PREVIOUS_CONTEXT_DB)).map_err(failed)?;
    Ok(outcome)
}

/// The store with its write-ahead log, which can hold most of its newest rows.
fn database(store: &Path) -> io::Result<Option<(PathBuf, u64)>> {
    let bytes = |path: &Path| match std::fs::metadata(path) {
        Ok(file) => Ok(Some(file.len())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    let Some(mut total) = bytes(store)? else {
        return Ok(None);
    };
    for suffix in ["-wal", "-shm"] {
        let mut path = store.as_os_str().to_owned();
        path.push(suffix);
        total += bytes(Path::new(&path))?.unwrap_or(0);
    }
    Ok(Some((store.to_owned(), total)))
}

fn clean(folder: &Path, yes: bool) -> io::Result<Outcome> {
    let mut outcome = Outcome {
        dry_run: !yes,
        ..Outcome::default()
    };
    let mut doomed = Vec::new();
    let entries = match std::fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(outcome),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let whole = name == MODELS;
        if !whole && !half_removed(&name) {
            continue;
        }
        // `DirEntry::file_type` doesn't follow a link. Its target may be a
        // folder that other programs use, so it is never touched.
        if entry.file_type()?.is_dir() {
            doomed.push((entry.path(), whole));
        } else if whole {
            outcome.kept = Some(format!(
                "{} is a link or a file, not Legacy Magic Context's own folder.",
                entry.path().display()
            ));
        }
    }
    for (path, whole) in doomed {
        let bytes = size(&path)?;
        if yes {
            if let Err(error) = remove(&path, whole) {
                outcome.failed = true;
                outcome.kept = Some(format!("{} could not be removed: {error}", path.display()));
                continue;
            }
        }
        outcome.model = Some(outcome.model.unwrap_or(0) + bytes);
    }
    Ok(outcome)
}

/// The old plugin takes any `models` folder for a complete download. Rename
/// it first, so that a removal that is cut off never leaves half a model
/// under that name; the next run removes what is left.
fn remove(path: &Path, whole: bool) -> io::Result<()> {
    let taken: PathBuf = if whole {
        let taken = path.with_file_name(format!("{REMOVING}{}", std::process::id()));
        std::fs::rename(path, &taken)?;
        taken
    } else {
        path.to_owned()
    };
    std::fs::remove_dir_all(taken)
}

fn size(path: &Path) -> io::Result<u64> {
    let mut bytes = 0;
    let mut folders = vec![path.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                folders.push(entry.path());
            } else {
                bytes += entry.metadata()?.len();
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn model(folder: &Path, name: &str) {
        let nested = folder.join(name).join("maker/small-model/onnx");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("model.onnx"), [0; 700]).unwrap();
        fs::write(folder.join(name).join("config.json"), [0; 50]).unwrap();
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_look_changes_nothing_and_a_removal_takes_only_the_model() {
        let dir = tempfile::tempdir().unwrap();
        model(dir.path(), "models");
        fs::write(dir.path().join("context.db"), "the old store").unwrap();
        fs::create_dir(dir.path().join("models-of-mine")).unwrap();

        let look = clean(dir.path(), false).unwrap();
        assert_eq!(
            look.json(),
            json!({"dry_run":true,"removed":[{"what":"model","bytes":750}],"kept":[],"freed_bytes":0,"old_database":null})
        );
        assert_eq!(
            names(dir.path()),
            ["context.db", "models", "models-of-mine"]
        );

        let removed = clean(dir.path(), true).unwrap();
        assert_eq!(
            removed.json(),
            json!({"dry_run":false,"removed":[{"what":"model","bytes":750}],"kept":[],"freed_bytes":750,"old_database":null})
        );
        assert_eq!(names(dir.path()), ["context.db", "models-of-mine"]);

        let again = clean(dir.path(), true).unwrap();
        assert_eq!(
            again.json(),
            json!({"dry_run":false,"removed":[],"kept":[],"freed_bytes":0,"old_database":null})
        );
        assert!(!again.failed);
        assert_eq!(
            clean(&dir.path().join("missing"), true).unwrap().model,
            None
        );
    }

    #[test]
    fn the_old_store_is_named_with_its_log_and_stays() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("context.db");
        assert_eq!(database(&store).unwrap(), None);
        fs::write(&store, [0; 40]).unwrap();
        fs::write(dir.path().join("context.db-wal"), [0; 2]).unwrap();
        assert_eq!(database(&store).unwrap(), Some((store.clone(), 42)));
        clean(dir.path(), true).unwrap();
        assert_eq!(names(dir.path()), ["context.db", "context.db-wal"]);
    }

    #[test]
    fn a_removal_that_was_cut_off_is_finished_by_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        model(dir.path(), "models.removing-17");
        let own = [
            "models.removing-",
            "models.removing-+17",
            "models.removing-17-copy",
            "models.removing-backup",
        ];
        for name in own {
            model(dir.path(), name);
        }
        assert_eq!(clean(dir.path(), true).unwrap().model, Some(750));
        assert_eq!(names(dir.path()), own);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_and_its_target_stay() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        model(elsewhere.path(), "shared");
        std::os::unix::fs::symlink(elsewhere.path().join("shared"), dir.path().join("models"))
            .unwrap();
        let outcome = clean(dir.path(), true).unwrap();
        assert_eq!(outcome.model, None);
        assert!(outcome.kept.is_some());
        assert_eq!(names(dir.path()), ["models"]);
        assert_eq!(size(&elsewhere.path().join("shared")).unwrap(), 750);
    }

    #[test]
    fn only_the_two_options_are_taken_and_each_once() {
        let parse = |list: &[&str]| args(&list.iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!(
            parse(&["--yes", "--json"]),
            Ok(Args {
                yes: true,
                json: true
            })
        );
        assert!(parse(&["--yes", "--yes"]).is_err());
        assert!(parse(&["models"]).is_err());
    }
}
