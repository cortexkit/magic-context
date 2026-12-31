//! Standalone hosts and ck-mc share one data directory, including test isolation.

use std::io;
use std::path::{Path, PathBuf};

use cortexkit_paths::{EnvSource, SystemEnv};

pub const MODULE_DIR: &str = "magic-context";
pub const CONTEXT_DB: &str = "mc.db";
pub const PREVIOUS_CONTEXT_DB: &str = "context.db";
pub const SESSION_DB: &str = "sessions.db";

pub fn context_db_path() -> Result<PathBuf, String> {
    let path = resolve_context_db_path(&SystemEnv, std::env::home_dir)?;
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink())
        && path
            .canonicalize()
            .is_ok_and(|real| real.file_name() == Some(PREVIOUS_CONTEXT_DB.as_ref()))
    {
        return Err(format!(
            "ck-mc: {} points to context.db; select the module's mc.db instead",
            path.display()
        ));
    }
    Ok(path)
}

/// Select the pre-split `context.db` path, never the module's store.
pub fn old_context_db_path() -> Result<PathBuf, String> {
    resolve_old_context_db_path(&SystemEnv)
}

fn resolve_old_context_db_path(env: &impl EnvSource) -> Result<PathBuf, String> {
    let ContextPaths { module, plugin } = match context_paths_override(env) {
        Some(paths) => paths,
        None => default_context_paths(env).map_err(|error| {
            format!("ck-mc: cannot resolve context.db ({error}); set MAGIC_CONTEXT_STORAGE_DIR to the store directory")
        })?,
    };
    if plugin == module
        || same_store_file(&plugin, &module).map_err(|error| {
            format!("ck-mc: cannot verify the context.db and mc.db split: {error}")
        })?
    {
        return Err(format!(
            "ck-mc: context.db and mc.db resolve to the same file ({} and {}); select separate stores",
            plugin.display(),
            module.display()
        ));
    }
    Ok(plugin)
}

/// The folder in which the old plugin keeps everything of its own, its
/// downloaded search model for example. It follows the plugin's rule
/// (`getMagicContextStorageResolution`), which knows none of this module's
/// variables: `MAGIC_CONTEXT_DB` can point into a folder that the plugin has
/// never used.
pub fn old_plugin_dir() -> Result<PathBuf, String> {
    resolve_old_plugin_dir(&SystemEnv, std::env::home_dir)
}

fn resolve_old_plugin_dir(
    env: &impl EnvSource,
    os_home: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    let in_data_home = |home: String| Path::new(&home).join("cortexkit").join(MODULE_DIR);
    let data_home = trimmed_var(env, "XDG_DATA_HOME");
    let dir = if let Some(test_data) = trimmed_var(env, "MAGIC_CONTEXT_TEST_DATA_DIR") {
        in_data_home(data_home.unwrap_or(test_data))
    } else if let Some(dir) = trimmed_var(env, "MAGIC_CONTEXT_STORAGE_DIR") {
        PathBuf::from(dir)
    } else if let Some(home) = data_home {
        in_data_home(home)
    } else {
        // The plugin uses this folder on Windows as well.
        os_home()
            .filter(|home| !home.as_os_str().is_empty())
            .ok_or("ck-mc: cannot tell the old plugin's folder: there is no home folder")?
            .join(".local/share/cortexkit")
            .join(MODULE_DIR)
    };
    // The plugin refuses a relative storage folder. It would take a relative
    // data home from the folder that its own program ran in, which nobody
    // here knows.
    if dir.is_absolute() {
        Ok(dir)
    } else {
        Err(format!(
            "ck-mc: cannot tell the old plugin's folder: {} isn't an absolute path",
            dir.display()
        ))
    }
}

/// Paths can alias even when only their parents canonicalize, or when their
/// names differ but the filesystem resolves both to the same file.
pub fn same_store_file(left: &Path, right: &Path) -> io::Result<bool> {
    fn canonical_parent(path: &Path) -> io::Result<Option<PathBuf>> {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("store path has no file name"))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Ok(existing(parent.canonicalize())?.map(|parent| parent.join(name)))
    }

    let (Some(left), Some(right)) = (canonical_parent(left)?, canonical_parent(right)?) else {
        return Ok(false);
    };
    if left == right {
        return Ok(true);
    }
    match (file_identity(&left)?, file_identity(&right)?) {
        (Some(left), Some(right)) => Ok(left == right),
        _ => Ok(false),
    }
}

fn existing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn file_identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    Ok(existing(path.metadata())?.map(|meta| (meta.dev(), meta.ino())))
}

#[cfg(windows)]
fn file_identity(path: &Path) -> io::Result<Option<(u32, u64)>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
    let handle = existing(
        std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .open(path),
    )?;
    handle
        .map(|file| crate::windows_file::information(&file).map(|info| info.identity))
        .transpose()
}

pub fn store_path(context_db: &Path) -> Result<PathBuf, String> {
    let store = resolve_store_path(&SystemEnv, context_db);
    let context_default = context_db.with_file_name("sessions.db");
    let store_default = store.with_file_name("sessions.db");
    refuse_previous_store(&context_default)?;
    if store_default != context_default {
        refuse_previous_store(&store_default)?;
    }
    Ok(store)
}

fn refuse_previous_store(current: &Path) -> Result<(), String> {
    let previous = current.with_file_name("mode3.db");
    if !store_file_exists(&previous)? {
        return Ok(());
    }
    let dir = current
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let reason = if store_file_exists(current)? {
        "both mode3.db and sessions.db exist; stop the module and determine which file holds the session state before moving either file"
    } else {
        "mode3.db has not been renamed; stop the module and rename mode3.db to sessions.db (also rename mode3.db-wal and mode3.db-shm to sessions.db-wal and sessions.db-shm if present), or place the build with scripts/place-ck-mc.sh to rename it"
    };
    Err(format!(
        "ck-mc: cannot open the session store in {}: {reason}",
        dir.display()
    ))
}

// Count a dangling link as present; creating a new store must not hide it.
pub fn store_file_exists(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("ck-mc: cannot check {}: {error}", path.display())),
    }
}

fn resolve_store_path(env: &impl EnvSource, context_db: &Path) -> PathBuf {
    path_var(env, "MAGIC_CONTEXT_SESSIONS_STORE")
        .unwrap_or_else(|| context_db.with_file_name(SESSION_DB))
}

fn path_var(env: &impl EnvSource, name: &str) -> Option<PathBuf> {
    env.var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn trimmed_var(env: &impl EnvSource, name: &str) -> Option<String> {
    env.var_os(name)
        .and_then(|value| value.into_string().ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

struct ContextPaths {
    module: PathBuf,
    plugin: PathBuf,
}

impl ContextPaths {
    fn in_dir(dir: &Path) -> Self {
        Self {
            module: dir.join(CONTEXT_DB),
            plugin: dir.join(PREVIOUS_CONTEXT_DB),
        }
    }
}

fn context_paths_override(env: &impl EnvSource) -> Option<ContextPaths> {
    if let Some(explicit) = path_var(env, "MAGIC_CONTEXT_DB") {
        // Keep the override's directory without sending ck-mc to the plugin's file.
        let module = if explicit.file_name() == Some(PREVIOUS_CONTEXT_DB.as_ref()) {
            explicit.with_file_name(CONTEXT_DB)
        } else {
            explicit.clone()
        };
        return Some(ContextPaths {
            module,
            plugin: explicit,
        });
    }
    if let Some(test_data) = trimmed_var(env, "MAGIC_CONTEXT_TEST_DATA_DIR") {
        // A per-test XDG home wins over the shared test root, as it does in the host.
        let home = trimmed_var(env, "XDG_DATA_HOME").unwrap_or(test_data);
        return Some(ContextPaths::in_dir(
            &Path::new(&home).join("cortexkit").join(MODULE_DIR),
        ));
    }
    trimmed_var(env, "MAGIC_CONTEXT_STORAGE_DIR").map(|dir| ContextPaths::in_dir(Path::new(&dir)))
}

fn default_context_paths(env: &impl EnvSource) -> Result<ContextPaths, String> {
    cortexkit_paths::with_env(env)
        .cortexkit_data_dir()
        .map(|root| ContextPaths::in_dir(&root.join(MODULE_DIR)))
        .map_err(|error| error.to_string())
}

fn resolve_context_db_path(
    env: &impl EnvSource,
    os_home: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    if let Some(paths) = context_paths_override(env) {
        return Ok(paths.module);
    }
    let old = legacy_default_context_db_path(env, os_home);
    match default_context_paths(env) {
        Ok(ContextPaths { module: path, .. }) => {
            if old != path && !env.path_exists(&path) && env.path_exists(&old) {
                tracing::warn!(
                    previous_path = %old.display(),
                    path = %path.display(),
                    "ck-mc: mc.db exists at the previous path but not at the resolved path; move the store or set MAGIC_CONTEXT_STORAGE_DIR to its directory"
                );
            }
            Ok(path)
        }
        Err(error) => {
            let mut message = format!(
                "ck-mc: cannot resolve mc.db ({error}); set MAGIC_CONTEXT_STORAGE_DIR to the store directory"
            );
            if env.path_exists(&old) {
                use std::fmt::Write as _;
                let _ = write!(message, "; previous store: {}", old.display());
                tracing::warn!(
                    %error,
                    previous_path = %old.display(),
                    "ck-mc: cannot resolve mc.db but the previous store exists; set MAGIC_CONTEXT_STORAGE_DIR to the store directory"
                );
            }
            Err(message)
        }
    }
}

/// The shared data root, if the environment identifies one. Store-specific
/// overrides do not move the rest of CortexKit's data.
pub fn cortexkit_data_root() -> Option<PathBuf> {
    cortexkit_paths::cortexkit_data_dir().ok()
}

/// Where this module looked for its store before it used the shared path
/// resolver. This path is only checked for a warning;
/// it must never select where ck-mc opens a store.
fn legacy_default_context_db_path(
    env: &impl EnvSource,
    os_home: impl FnOnce() -> Option<PathBuf>,
) -> PathBuf {
    let root = match trimmed_var(env, "XDG_DATA_HOME") {
        Some(data_home) => Path::new(&data_home).join("cortexkit"),
        None => {
            let home = path_var(env, "HOME");
            #[cfg(windows)]
            let home = path_var(env, "USERPROFILE").or(home);
            home.or_else(|| os_home().filter(|home| !home.as_os_str().is_empty()))
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".local/share/cortexkit")
        }
    };
    root.join(MODULE_DIR).join(CONTEXT_DB)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[derive(Default)]
    struct TestEnv<'a> {
        vars: &'a [(&'a str, &'a str)],
        existing: &'a [&'a str],
    }

    impl EnvSource for TestEnv<'_> {
        fn var_os(&self, name: &str) -> Option<OsString> {
            self.vars
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).into())
        }

        fn path_exists(&self, path: &Path) -> bool {
            self.existing.iter().any(|item| Path::new(item) == path)
        }
    }

    #[cfg(unix)]
    #[test]
    fn normal_unix_storage_paths_match_the_previous_bytes() {
        const HOME: &str = "/home/fixture";
        const HOME_ROOT: &str = "/home/fixture/.local/share/cortexkit";
        const HOME_DB: &str = "/home/fixture/.local/share/cortexkit/magic-context/mc.db";
        const XDG_ROOT: &str = "/xdg/cortexkit";
        const XDG_DB: &str = "/xdg/cortexkit/magic-context/mc.db";
        struct Case<'a> {
            vars: &'a [(&'a str, &'a str)],
            root: &'a str,
            db: &'a str,
            store_override: Option<&'a str>,
        }
        let cases = [
            Case {
                vars: &[],
                root: HOME_ROOT,
                db: HOME_DB,
                store_override: None,
            },
            Case {
                vars: &[("XDG_DATA_HOME", "/xdg")],
                root: XDG_ROOT,
                db: XDG_DB,
                store_override: None,
            },
            Case {
                vars: &[
                    ("XDG_DATA_HOME", ""),
                    ("MAGIC_CONTEXT_DB", ""),
                    ("MAGIC_CONTEXT_TEST_DATA_DIR", " "),
                    ("MAGIC_CONTEXT_STORAGE_DIR", ""),
                    ("MAGIC_CONTEXT_SESSIONS_STORE", ""),
                ],
                root: HOME_ROOT,
                db: HOME_DB,
                store_override: None,
            },
            Case {
                vars: &[
                    ("XDG_DATA_HOME", "/xdg"),
                    ("MAGIC_CONTEXT_STORAGE_DIR", " explicit "),
                ],
                root: XDG_ROOT,
                db: "explicit/mc.db",
                store_override: None,
            },
            Case {
                vars: &[
                    ("MAGIC_CONTEXT_TEST_DATA_DIR", " test "),
                    ("MAGIC_CONTEXT_STORAGE_DIR", "explicit"),
                ],
                root: HOME_ROOT,
                db: "test/cortexkit/magic-context/mc.db",
                store_override: None,
            },
            Case {
                vars: &[
                    ("MAGIC_CONTEXT_TEST_DATA_DIR", "test"),
                    ("XDG_DATA_HOME", "/xdg"),
                    ("MAGIC_CONTEXT_STORAGE_DIR", "explicit"),
                ],
                root: XDG_ROOT,
                db: XDG_DB,
                store_override: None,
            },
            Case {
                vars: &[
                    ("MAGIC_CONTEXT_TEST_DATA_DIR", "test"),
                    ("XDG_DATA_HOME", " relative "),
                ],
                root: HOME_ROOT,
                db: "relative/cortexkit/magic-context/mc.db",
                store_override: None,
            },
            Case {
                vars: &[
                    ("MAGIC_CONTEXT_DB", " selected.db "),
                    ("MAGIC_CONTEXT_TEST_DATA_DIR", "test"),
                    ("MAGIC_CONTEXT_STORAGE_DIR", "explicit"),
                    ("MAGIC_CONTEXT_SESSIONS_STORE", " selected-sessions.db "),
                ],
                root: HOME_ROOT,
                db: " selected.db ",
                store_override: Some(" selected-sessions.db "),
            },
            Case {
                vars: &[("MAGIC_CONTEXT_DB", "custom/context.db")],
                root: HOME_ROOT,
                db: "custom/mc.db",
                store_override: None,
            },
        ];
        for Case {
            vars,
            root,
            db,
            store_override,
        } in cases
        {
            let vars = [("HOME", HOME)]
                .into_iter()
                .chain(vars.iter().copied())
                .collect::<Vec<_>>();
            let env = TestEnv {
                vars: &vars,
                existing: &[HOME_DB, XDG_DB],
            };
            let (actual, log) = crate::test_log::logged(|| resolve_context_db_path(&env, || None));
            let actual = actual.unwrap();
            assert_eq!(actual.as_os_str(), db, "{vars:?}");
            assert!(log.is_empty(), "{vars:?}: {log}");
            if db == " selected.db " {
                assert!(resolve_old_context_db_path(&env)
                    .unwrap_err()
                    .contains("resolve to the same file"));
            } else {
                assert_eq!(
                    resolve_old_context_db_path(&env).unwrap(),
                    Path::new(db).with_file_name(PREVIOUS_CONTEXT_DB),
                    "{vars:?}"
                );
            }
            assert_eq!(
                cortexkit_paths::with_env(&env)
                    .cortexkit_data_dir()
                    .unwrap()
                    .as_os_str(),
                root,
                "{vars:?}"
            );
            let expected_store = store_override.map_or_else(
                || Path::new(db).with_file_name("sessions.db"),
                PathBuf::from,
            );
            assert_eq!(
                resolve_store_path(&env, &actual).as_os_str(),
                expected_store.as_os_str(),
                "{vars:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn context_path_warns_when_shared_resolution_leaves_an_old_store_behind() {
        const HOME_DB: &str = "/home/fixture/.local/share/cortexkit/magic-context/mc.db";
        let cases = [
            (
                "/home/fixture",
                "relative",
                "relative/cortexkit/magic-context/mc.db",
                Some(HOME_DB),
            ),
            (
                "/home/fixture",
                " /xdg ",
                "/xdg/cortexkit/magic-context/mc.db",
                Some(HOME_DB),
            ),
            (
                "/home/fixture",
                "/xdg ",
                "/xdg/cortexkit/magic-context/mc.db",
                Some("/xdg /cortexkit/magic-context/mc.db"),
            ),
            ("", "", HOME_DB, None),
        ];
        for (home, xdg, old, resolved) in cases {
            let check = |existing: &[&str], warn| {
                let env = TestEnv {
                    vars: &[("HOME", home), ("XDG_DATA_HOME", xdg)],
                    existing,
                };
                let (result, log) = crate::test_log::logged(|| {
                    resolve_context_db_path(&env, || Some(PathBuf::from("/home/fixture")))
                });
                match resolved {
                    Some(path) => assert_eq!(result.unwrap().as_os_str(), path, "{xdg:?}"),
                    None => {
                        let error = result.unwrap_err();
                        assert!(
                            error.contains("could not resolve an absolute XDG_DATA_HOME"),
                            "{error}"
                        );
                        assert!(error.contains("MAGIC_CONTEXT_STORAGE_DIR"), "{error}");
                        assert_eq!(error.contains(old), warn, "{error}");
                    }
                }
                if warn {
                    assert_eq!(log.lines().count(), 1, "{xdg:?}: {log}");
                    assert!(
                        log.contains("WARN")
                            && log.contains(old)
                            && log.contains("MAGIC_CONTEXT_STORAGE_DIR"),
                        "{log}"
                    );
                    if let Some(path) = resolved {
                        assert!(
                            log.contains(path) && log.contains("move the store"),
                            "{log}"
                        );
                    }
                } else {
                    assert!(log.is_empty(), "{xdg:?}: {log}");
                }
            };
            check(&[], false);
            check(&[old][..], true);
            if let Some(new) = resolved {
                check(&[old, new][..], false);
            }
        }
    }

    #[test]
    fn explicit_store_directory_needs_no_user_home() {
        let env = TestEnv {
            vars: &[("HOME", ""), ("MAGIC_CONTEXT_STORAGE_DIR", " override ")],
            ..TestEnv::default()
        };
        let (result, log) = crate::test_log::logged(|| {
            resolve_context_db_path(&env, || {
                panic!("explicit override must skip the legacy lookup")
            })
        });
        assert_eq!(result.unwrap(), Path::new("override").join("mc.db"));
        assert!(log.is_empty());
    }

    #[test]
    fn old_context_override_keeps_context_db_but_never_selects_mc_db() {
        let dir = tempfile::tempdir().unwrap();
        for basename in ["context.db", "mc.db", "custom.db"] {
            let path = dir.path().join(basename);
            let env = TestEnv {
                vars: &[("MAGIC_CONTEXT_DB", path.to_str().unwrap())],
                ..TestEnv::default()
            };
            let result = resolve_old_context_db_path(&env);
            if basename == "context.db" {
                assert_eq!(result.unwrap(), path);
                assert_eq!(
                    resolve_context_db_path(&env, || None).unwrap(),
                    dir.path().join("mc.db")
                );
            } else {
                assert!(result.unwrap_err().contains("resolve to the same file"));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_old_plugins_folder_follows_the_plugins_own_rule() {
        const OF_HOME: &str = "/home/fixture/.local/share/cortexkit/magic-context";
        let db = ("MAGIC_CONTEXT_DB", "/project/context.db");
        let dir = ("MAGIC_CONTEXT_STORAGE_DIR", " /plugin ");
        let xdg = ("XDG_DATA_HOME", "/xdg");
        let test = ("MAGIC_CONTEXT_TEST_DATA_DIR", "/test");
        for (vars, expected) in [
            (&[][..], Some(OF_HOME)),
            (&[db][..], Some(OF_HOME)),
            (&[db, xdg][..], Some("/xdg/cortexkit/magic-context")),
            (&[db, dir, xdg][..], Some("/plugin")),
            (&[dir, test][..], Some("/test/cortexkit/magic-context")),
            (&[dir, test, xdg][..], Some("/xdg/cortexkit/magic-context")),
            (&[("MAGIC_CONTEXT_STORAGE_DIR", "relative"), xdg][..], None),
            (&[("XDG_DATA_HOME", "relative")][..], None),
        ] {
            let env = TestEnv {
                vars,
                ..TestEnv::default()
            };
            let found = resolve_old_plugin_dir(&env, || Some("/home/fixture".into()));
            assert_eq!(
                found.as_deref().ok(),
                expected.map(Path::new),
                "{vars:?}: {found:?}"
            );
        }
        assert!(resolve_old_plugin_dir(&TestEnv::default(), || None).is_err());
    }

    #[test]
    fn old_context_resolver_refuses_a_hard_link_to_module_store() {
        let dir = tempfile::tempdir().unwrap();
        let env = TestEnv {
            vars: &[("MAGIC_CONTEXT_STORAGE_DIR", dir.path().to_str().unwrap())],
            ..TestEnv::default()
        };
        let module = dir.path().join("mc.db");
        let old = dir.path().join("context.db");
        std::fs::write(&module, []).unwrap();
        std::fs::hard_link(&module, &old).unwrap();
        assert!(resolve_old_context_db_path(&env)
            .unwrap_err()
            .contains("resolve to the same file"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_uses_local_appdata_unless_only_the_roaming_folder_holds_data() {
        let vars = [
            ("USERPROFILE", r"C:\profile"),
            ("LOCALAPPDATA", r"C:\local"),
            ("APPDATA", r"C:\roaming"),
        ];
        for (existing, expected) in [
            (&[][..], r"C:\local\cortexkit\magic-context\mc.db"),
            // Settings live in the roaming folder too, so the folder alone
            // is no sign of an older install. Its `run` folder is.
            (
                &[r"C:\roaming\cortexkit"][..],
                r"C:\local\cortexkit\magic-context\mc.db",
            ),
            (
                &[r"C:\roaming\cortexkit", r"C:\roaming\cortexkit\run"][..],
                r"C:\roaming\cortexkit\magic-context\mc.db",
            ),
            (
                &[r"C:\roaming\cortexkit\run", r"C:\local\cortexkit"][..],
                r"C:\local\cortexkit\magic-context\mc.db",
            ),
        ] {
            let env = TestEnv {
                vars: &vars,
                existing,
            };
            assert_eq!(
                resolve_context_db_path(&env, || None).unwrap().as_os_str(),
                expected
            );
        }
    }
}
