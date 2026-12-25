use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::antigravity_sessions;
use crate::broca_wal;
use crate::external_cache_sessions;
use crate::pi_sessions;
use crate::project_identity::{basename, normalize_stored_project_path};
#[path = "historian_telemetry.rs"]
mod historian_telemetry;
pub use historian_telemetry::{count_historian_runs, get_subagent_invocations, SubagentInvocation};

pub fn resolve_db_path() -> Option<PathBuf> {
    // Keep the dashboard on the same harness-side database as the plugin. An
    // explicit override is a complete absolute storage directory; do not fall
    // back to XDG/legacy paths when it is invalid or the DB is not created yet.
    if let Ok(raw) = std::env::var("MAGIC_CONTEXT_STORAGE_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let explicit = PathBuf::from(trimmed);
            if !explicit.is_absolute() {
                return None;
            }
            let path = explicit.join("context.db");
            return path.exists().then_some(path);
        }
    }

    // The magic-context plugin uses XDG_DATA_HOME or ~/.local/share on ALL platforms
    // (see packages/plugin/src/shared/data-path.ts). On Windows this means
    // C:\Users\<user>\.local\share — NOT %APPDATA%.
    //
    // Plugin v0.16+ stores data at the shared cortexkit path (cross-harness:
    // OpenCode + Pi share one DB). Older OpenCode-only installs lived under
    // opencode/storage/plugin/magic-context. We prefer the new location and
    // fall back to the legacy path so the dashboard keeps working when the
    // user hasn't restarted OpenCode since the upgrade.
    let data_dir = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            dirs::home_dir()
                .unwrap_or_default()
                .join(".local")
                .join("share")
        });

    let shared_path = data_dir
        .join("cortexkit")
        .join("magic-context")
        .join("context.db");
    if shared_path.exists() {
        return Some(shared_path);
    }

    let legacy_path = data_dir
        .join("opencode")
        .join("storage")
        .join("plugin")
        .join("magic-context")
        .join("context.db");
    if legacy_path.exists() {
        Some(legacy_path)
    } else {
        None
    }
}

#[cfg(test)]
mod storage_path_tests {
    use super::resolve_db_path;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn explicit_absolute_storage_override_beats_xdg_and_rejects_relative() {
        let mut env = crate::test_env::EnvGuard::new();
        let root = tempfile::tempdir().unwrap();
        let explicit = root.path().join("shared");
        fs::create_dir_all(&explicit).unwrap();
        let explicit_db = explicit.join("context.db");
        fs::write(&explicit_db, b"sqlite-fixture").unwrap();
        let xdg = root.path().join("xdg");
        fs::create_dir_all(xdg.join("cortexkit/magic-context")).unwrap();
        let xdg_db = xdg.join("cortexkit/magic-context/context.db");
        fs::write(&xdg_db, b"xdg-fixture").unwrap();

        env.set("MAGIC_CONTEXT_STORAGE_DIR", &explicit);
        env.set("XDG_DATA_HOME", &xdg);
        assert!(resolve_db_path().unwrap().starts_with(root.path()));
        assert_eq!(resolve_db_path(), Some(PathBuf::from(&explicit_db)));

        env.set("MAGIC_CONTEXT_STORAGE_DIR", "relative/shared");
        assert_eq!(resolve_db_path(), None);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeDbResolution {
    pub path: PathBuf,
    pub source: &'static str,
    pub channel: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedOpenCodeDbResolution {
    key: String,
    resolution: OpenCodeDbResolution,
    existed: bool,
}

static OPENCODE_DB_RESOLUTION: OnceLock<RwLock<Option<CachedOpenCodeDbResolution>>> =
    OnceLock::new();

fn opencode_data_dir() -> PathBuf {
    std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            dirs::home_dir()
                .unwrap_or_default()
                .join(".local")
                .join("share")
        })
        .join("opencode")
}

fn opencode_resolution_key(data_dir: &Path, overrides: &OpenCodeDbOverrides) -> String {
    [
        data_dir.to_string_lossy().to_string(),
        overrides.explicit.clone().unwrap_or_default(),
        overrides.disable_channel_db.clone().unwrap_or_default(),
        overrides.channel.clone().unwrap_or_default(),
    ]
    .join("\0")
}

fn opencode_channel_path(data_dir: &Path, channel: &str) -> PathBuf {
    if matches!(channel, "latest" | "beta" | "prod") {
        data_dir.join("opencode.db")
    } else {
        data_dir.join(format!("opencode-{channel}.db"))
    }
}

fn opencode_candidate_names(data_dir: &Path) -> Vec<String> {
    let mut names = vec![
        "opencode.db".to_string(),
        "opencode-local.db".to_string(),
        "opencode-dev.db".to_string(),
    ];
    let mut discovered = std::fs::read_dir(data_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let dynamic = name.starts_with("opencode-") && name.ends_with(".db");
            (dynamic && !names.contains(&name)).then_some(name)
        })
        .collect::<Vec<_>>();
    discovered.sort();
    names.extend(discovered);
    names
}

fn discover_opencode_db(data_dir: &Path) -> OpenCodeDbResolution {
    let mut selected: Option<(PathBuf, u128, usize)> = None;
    for (order, name) in opencode_candidate_names(data_dir).into_iter().enumerate() {
        let path = data_dir.join(&name);
        let Some(modified) = std::fs::metadata(&path)
            .ok()
            .filter(|metadata| metadata.is_file())
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
        else {
            continue;
        };
        let replace = selected
            .as_ref()
            .is_none_or(|(_, best_modified, best_order)| {
                modified > *best_modified || (modified == *best_modified && order < *best_order)
            });
        if replace {
            selected = Some((path, modified, order));
        }
    }

    let Some((path, _, _)) = selected else {
        return OpenCodeDbResolution {
            path: data_dir.join("opencode.db"),
            source: "default",
            channel: None,
        };
    };
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let channel = if name == "opencode.db" {
        None
    } else {
        name.strip_prefix("opencode-")
            .and_then(|value| value.strip_suffix(".db"))
            .map(str::to_string)
    };
    OpenCodeDbResolution {
        path,
        source: "discovered",
        channel,
    }
}

#[derive(Default)]
pub struct OpenCodeDbOverrides {
    pub explicit: Option<String>,
    pub disable_channel_db: Option<String>,
    pub channel: Option<String>,
}

/// Resolve the OpenCode store without consulting process environment or cache.
pub fn resolve_opencode_db_for(
    data_home: &Path,
    overrides: &OpenCodeDbOverrides,
) -> OpenCodeDbResolution {
    let data_dir = &data_home.join("opencode");
    if let Some(explicit) = overrides
        .explicit
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        let raw = PathBuf::from(explicit);
        return OpenCodeDbResolution {
            path: if explicit == ":memory:" || raw.is_absolute() {
                raw
            } else {
                data_dir.join(raw)
            },
            source: "OPENCODE_DB",
            channel: None,
        };
    }

    if matches!(overrides.disable_channel_db.as_deref(), Some("1" | "true")) {
        return OpenCodeDbResolution {
            path: data_dir.join("opencode.db"),
            source: "default",
            channel: None,
        };
    }

    if let Some(channel) = overrides
        .channel
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        return OpenCodeDbResolution {
            path: opencode_channel_path(data_dir, channel),
            source: "channel",
            channel: Some(channel.to_string()),
        };
    }

    discover_opencode_db(data_dir)
}

pub fn resolve_opencode_db() -> OpenCodeDbResolution {
    let data_home = data_home();
    let overrides = opencode_overrides();
    let key = opencode_resolution_key(&data_home, &overrides);
    let cache = OPENCODE_DB_RESOLUTION.get_or_init(|| RwLock::new(None));
    if let Ok(guard) = cache.read() {
        if let Some(cached) = guard.as_ref() {
            if cached.key == key && cached.existed && cached.resolution.path.exists() {
                return cached.resolution.clone();
            }
        }
    }
    let resolution = resolve_opencode_db_for(&data_home, &overrides);
    let existed = resolution.path != Path::new(":memory:") && resolution.path.exists();
    if let Ok(mut guard) = cache.write() {
        *guard = Some(CachedOpenCodeDbResolution {
            key,
            resolution: resolution.clone(),
            existed,
        });
    }
    resolution
}

pub fn data_home() -> PathBuf {
    std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dirs::home_dir().unwrap_or_default().join(".local/share"))
}

pub fn opencode_overrides() -> OpenCodeDbOverrides {
    OpenCodeDbOverrides {
        explicit: std::env::var("OPENCODE_DB").ok(),
        disable_channel_db: std::env::var("OPENCODE_DISABLE_CHANNEL_DB").ok(),
        channel: std::env::var("OPENCODE_CHANNEL").ok(),
    }
}

pub fn resolve_opencode_db_path_for(
    data_home: &Path,
    overrides: &OpenCodeDbOverrides,
) -> Option<PathBuf> {
    let resolution = resolve_opencode_db_for(data_home, overrides);
    (resolution.path != Path::new(":memory:") && resolution.path.exists())
        .then_some(resolution.path)
}

pub fn resolve_opencode_db_path() -> Option<PathBuf> {
    let data_home = data_home();
    let overrides = opencode_overrides();
    resolve_opencode_db_path_for(&data_home, &overrides)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenCodeStoreGeneration {
    V1,
    V2,
}

#[derive(Debug)]
struct OpenCodeSessions {
    generations: Vec<OpenCodeStoreGeneration>,
    owners: HashMap<String, OpenCodeStoreGeneration>,
}

impl OpenCodeSessions {
    fn owner(&self, id: &str) -> Option<OpenCodeStoreGeneration> {
        self.owners.get(id).copied()
    }

    fn owns(&self, id: &str, generation: OpenCodeStoreGeneration) -> bool {
        self.owner(id) == Some(generation)
    }
}

fn resolve_opencode_sessions(conn: &Connection) -> Result<OpenCodeSessions, rusqlite::Error> {
    let generations = opencode_store_generations(conn)?;
    let mut owners = HashMap::new();
    for &generation in &generations {
        if !table_exists(conn, opencode_session_table(generation)) {
            continue;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT id FROM {}",
            opencode_session_table(generation)
        ))?;
        for id in stmt.query_map([], |row| row.get::<_, String>(0))? {
            owners.insert(id?, generation);
        }
    }
    Ok(OpenCodeSessions {
        generations,
        owners,
    })
}

/// The session generations an OpenCode store holds, oldest first. A later
/// generation's row owns an id both tables hold.
fn opencode_store_generations(
    conn: &Connection,
) -> Result<Vec<OpenCodeStoreGeneration>, rusqlite::Error> {
    let mut generations = Vec::new();
    // OpenCode 1 can create session_message before an upgrade, so its
    // presence alone does not identify V2. Only a populated session_v2
    // alongside session_message adds V2 ownership to a mixed store.
    let has_v1 = table_exists(conn, "session");
    let has_v2 = table_exists(conn, "session_message") && table_exists(conn, "session_v2");
    if has_v1 {
        generations.push(OpenCodeStoreGeneration::V1);
    }
    if has_v2
        && (!has_v1
            || conn.query_row("SELECT EXISTS(SELECT 1 FROM session_v2)", [], |row| {
                row.get::<_, bool>(0)
            })?)
    {
        generations.push(OpenCodeStoreGeneration::V2);
    }
    if generations.is_empty() && table_exists(conn, "project") {
        generations.push(OpenCodeStoreGeneration::V1);
    }
    if generations.is_empty() {
        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "OpenCode store generation is unknown",
            ),
        )));
    }
    Ok(generations)
}

fn open_opencode_sessions(
    path: &PathBuf,
) -> Result<(Connection, OpenCodeSessions), rusqlite::Error> {
    let conn = open_readonly(path)?;
    let sessions = resolve_opencode_sessions(&conn)?;
    Ok((conn, sessions))
}

#[cfg(test)]
fn opencode_store_generation(
    conn: &Connection,
) -> Result<OpenCodeStoreGeneration, rusqlite::Error> {
    let table_exists = |name: &str| -> Result<bool, rusqlite::Error> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [name],
            |row| row.get(0),
        )
    };
    // These schema tests preserve recognition of older message/part and
    // session/project layouts; production readers resolve session ownership.
    if table_exists("message")? && table_exists("part")? {
        return Ok(OpenCodeStoreGeneration::V1);
    }
    if table_exists("session_message")? {
        return Ok(OpenCodeStoreGeneration::V2);
    }
    if table_exists("session")? || table_exists("project")? {
        return Ok(OpenCodeStoreGeneration::V1);
    }
    Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OpenCode store generation is unknown; refusing generation-specific database access",
        ),
    )))
}

pub fn open_opencode_readonly(
    path: &PathBuf,
) -> Result<(Connection, OpenCodeStoreGeneration), rusqlite::Error> {
    let conn = open_readonly(path)?;
    let resolved = resolve_opencode_sessions(&conn)?;
    let generation = *resolved.generations.last().expect("resolved generation");
    Ok((conn, generation))
}

/// The session table for one generation. Converted stores retain `session`
/// alongside `session_v2`; the session index selects which row owns each ID.
fn opencode_session_table(generation: OpenCodeStoreGeneration) -> &'static str {
    match generation {
        OpenCodeStoreGeneration::V1 => "session",
        OpenCodeStoreGeneration::V2 => "session_v2",
    }
}

fn opencode_db_probe_descriptions(resolution: &OpenCodeDbResolution) -> Vec<String> {
    let channel_db_disabled = matches!(
        std::env::var("OPENCODE_DISABLE_CHANNEL_DB").as_deref(),
        Ok("1" | "true")
    );
    if resolution.source == "OPENCODE_DB" || resolution.source == "channel" || channel_db_disabled {
        return vec![resolution.path.to_string_lossy().to_string()];
    }
    let data_dir = resolution
        .path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(opencode_data_dir);
    vec![
        data_dir.join("opencode.db").to_string_lossy().to_string(),
        data_dir
            .join("opencode-local.db")
            .to_string_lossy()
            .to_string(),
        data_dir
            .join("opencode-dev.db")
            .to_string_lossy()
            .to_string(),
        data_dir
            .join("opencode-<channel>.db")
            .to_string_lossy()
            .to_string(),
    ]
}

fn opencode_db_missing_message(resolution: &OpenCodeDbResolution) -> String {
    format!(
        "Magic Context cannot find OpenCode's session database (looked for {}). History compaction (historian) and the mid-turn valve are disabled until it is found; set OPENCODE_DB if OpenCode stores it elsewhere.",
        opencode_db_probe_descriptions(resolution).join(", ")
    )
}

#[cfg(test)]
mod opencode_store_generation_tests {
    use super::*;

    fn store_with(tables: &[&str]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        for table in tables {
            conn.execute_batch(&format!("CREATE TABLE {table} (id TEXT PRIMARY KEY)"))
                .unwrap();
        }
        conn
    }

    // Table set observed on a live OpenCode 1.18.30 store: the 1.x host already ships
    // session_message and session_v2 beside its own message/part tables, so the
    // presence of session_message must not classify the store as OpenCode 2.
    #[test]
    fn v1_store_carrying_session_message_stays_v1() {
        let conn = store_with(&[
            "message",
            "part",
            "project",
            "session",
            "session_message",
            "session_v2",
        ]);
        assert_eq!(
            opencode_store_generation(&conn).unwrap(),
            OpenCodeStoreGeneration::V1
        );
    }

    #[test]
    fn v2_store_without_v1_message_tables_is_v2() {
        let conn = store_with(&["project", "session_message", "session_v2", "workspace"]);
        assert_eq!(
            opencode_store_generation(&conn).unwrap(),
            OpenCodeStoreGeneration::V2
        );
    }

    #[test]
    fn v1_store_without_session_message_is_v1() {
        let conn = store_with(&["message", "part", "project", "session"]);
        assert_eq!(
            opencode_store_generation(&conn).unwrap(),
            OpenCodeStoreGeneration::V1
        );
    }

    #[test]
    fn schemaless_store_is_refused() {
        let conn = store_with(&[]);
        assert!(opencode_store_generation(&conn).is_err());
    }
}

#[cfg(test)]
mod opencode_path_tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn data_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("opencode");
        fs::create_dir_all(&data_dir).unwrap();
        (root, data_dir)
    }

    #[test]
    fn explicit_override_disable_and_channel_follow_opencode_order() {
        let (_root, data_dir) = data_dir();
        let absolute = data_dir.join("absolute.db");
        assert_eq!(
            resolve_opencode_db_for(
                data_dir.parent().unwrap(),
                &OpenCodeDbOverrides {
                    explicit: absolute.to_str().map(str::to_string),
                    disable_channel_db: Some("true".to_string()),
                    channel: Some("dev".to_string())
                }
            ),
            OpenCodeDbResolution {
                path: absolute,
                source: "OPENCODE_DB",
                channel: None,
            }
        );
        assert_eq!(
            resolve_opencode_db_for(
                data_dir.parent().unwrap(),
                &OpenCodeDbOverrides {
                    explicit: Some("relative.db".to_string()),
                    disable_channel_db: None,
                    channel: None
                }
            )
            .path,
            data_dir.join("relative.db")
        );
        assert_eq!(
            resolve_opencode_db_for(
                data_dir.parent().unwrap(),
                &OpenCodeDbOverrides {
                    explicit: None,
                    disable_channel_db: Some("1".to_string()),
                    channel: Some("dev".to_string())
                }
            ),
            OpenCodeDbResolution {
                path: data_dir.join("opencode.db"),
                source: "default",
                channel: None,
            }
        );
        assert_eq!(
            resolve_opencode_db_for(
                data_dir.parent().unwrap(),
                &OpenCodeDbOverrides {
                    explicit: None,
                    disable_channel_db: None,
                    channel: Some("dev".to_string())
                }
            ),
            OpenCodeDbResolution {
                path: data_dir.join("opencode-dev.db"),
                source: "channel",
                channel: Some("dev".to_string()),
            }
        );
        assert_eq!(
            resolve_opencode_db_for(
                data_dir.parent().unwrap(),
                &OpenCodeDbOverrides {
                    explicit: Some(":memory:".to_string()),
                    disable_channel_db: None,
                    channel: None
                }
            )
            .path,
            PathBuf::from(":memory:")
        );
    }

    #[test]
    fn discovery_selects_each_candidate_when_it_is_newest() {
        for selected in [
            "opencode.db",
            "opencode-local.db",
            "opencode-dev.db",
            "opencode-nightly.db",
        ] {
            let (_root, data_dir) = data_dir();
            for name in [
                "opencode.db",
                "opencode-local.db",
                "opencode-dev.db",
                "opencode-nightly.db",
            ] {
                if name != selected {
                    fs::write(data_dir.join(name), b"old").unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(10));
            fs::write(data_dir.join(selected), b"newest").unwrap();
            let resolution = discover_opencode_db(&data_dir);
            assert_eq!(resolution.path, data_dir.join(selected));
            assert_eq!(resolution.source, "discovered");
            assert_eq!(
                resolution.channel,
                (selected != "opencode.db")
                    .then(|| selected["opencode-".len()..selected.len() - ".db".len()].to_string())
            );
        }
    }

    #[test]
    fn missing_opencode_store_has_the_named_condition_text() {
        let (_root, data_dir) = data_dir();
        let resolution = discover_opencode_db(&data_dir);
        assert_eq!(
            resolution,
            OpenCodeDbResolution {
                path: data_dir.join("opencode.db"),
                source: "default",
                channel: None,
            }
        );
        let condition = opencode_db_missing_condition(&resolution);
        assert_eq!(condition.code, "opencode_db_missing");
        assert_eq!(
            condition.message,
            format!(
                "Magic Context cannot find OpenCode's session database (looked for {}, {}, {}, {}). History compaction (historian) and the mid-turn valve are disabled until it is found; set OPENCODE_DB if OpenCode stores it elsewhere.",
                data_dir.join("opencode.db").to_string_lossy(),
                data_dir.join("opencode-local.db").to_string_lossy(),
                data_dir.join("opencode-dev.db").to_string_lossy(),
                data_dir.join("opencode-<channel>.db").to_string_lossy(),
            )
        );
    }
}

/// Opens a read-only connection to the database in WAL mode.
pub fn open_readonly(path: &PathBuf) -> Result<Connection, rusqlite::Error> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // WAL mode is inherited from the plugin's read-write connection — no need to set it here.
    // busy_timeout is connection-local and safe on read-only connections.
    conn.pragma_update(None, "busy_timeout", 5000)?;
    Ok(conn)
}

fn ensure_context_store_uuid(conn: &Connection) -> Result<(), rusqlite::Error> {
    let has_table: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'context_store_meta'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if has_table.is_none() {
        return Ok(());
    }
    let existing: Option<String> = conn
        .query_row(
            "SELECT value FROM context_store_meta WHERE key = 'store_uuid'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if existing.is_some() {
        return Ok(());
    }
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|error| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(error.to_string())))
    })?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let uuid = format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    );
    crate::writer_diagnostics::statement("context_store_uuid", || {
        conn.execute(
        "INSERT INTO context_store_meta(key, value) VALUES ('store_uuid', ?1) ON CONFLICT(key) DO NOTHING",
        [&uuid],
    )
    })?;
    Ok(())
}

/// Opens a read-write connection for write operations (memory edits, queue entries).
pub fn open_readwrite(path: &PathBuf) -> Result<Connection, rusqlite::Error> {
    // READ_WRITE WITHOUT CREATE: if the DB file vanished after startup,
    // Connection::open would CREATE an empty SQLite file — violating the
    // "dashboard never owns the schema" boundary. The plugin owns DB lifecycle;
    // a missing file should error, not silently spawn a blank DB.
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // busy_timeout MUST come before journal_mode=WAL: setting WAL can itself need
    // the file lock, and with the timeout installed last a cold-open under
    // contention fails immediately with SQLITE_BUSY instead of waiting.
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // This opener has no module client, so a marker-less store cannot be classified as
    // regressed here. The later module handshake performs the authoritative reconciliation.
    ensure_context_store_uuid(&conn)?;
    Ok(conn)
}

// ── Memory types ──────────────────────────────────────────────

#[derive(Debug, Serialize, Clone)]
pub struct Memory {
    pub id: i64,
    pub project_path: String,
    pub category: String,
    pub content: String,
    pub normalized_hash: String,
    pub source_session_id: Option<String>,
    pub source_type: String,
    pub seen_count: i64,
    pub retrieval_count: i64,
    pub first_seen_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_seen_at: i64,
    pub last_retrieved_at: Option<i64>,
    pub status: String,
    pub expires_at: Option<i64>,
    pub verification_status: String,
    pub verified_at: Option<i64>,
    pub superseded_by_memory_id: Option<i64>,
    pub merged_from: Option<String>,
    pub metadata_json: Option<String>,
    /// Dreamer classify-memories outputs (v44). importance drives budget-trim
    /// ordering; scope/shareable are advisory.
    pub importance: i64,
    pub scope: String,
    pub shareable: bool,
    pub has_embedding: bool,
    /// Member `display_name` when listing memories under a workspace filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_display_name: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct MemoryStats {
    pub total: i64,
    pub active: i64,
    pub permanent: i64,
    pub archived: i64,
    pub with_embeddings: i64,
    pub categories: Vec<CategoryCount>,
}

/// Filters for [`get_memory_stats_scoped`]. Summary totals stay project-scoped.
/// `categories` follows the memory list: an exact status, or archived rows
/// omitted unless `include_archived` is set, plus the same search text.
#[derive(Clone, Copy)]
pub struct MemoryStatsScope<'a> {
    pub project: Option<&'a str>,
    pub workspace_id: Option<i64>,
    pub status: Option<&'a str>,
    pub search: Option<&'a str>,
    pub include_archived: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct Primer {
    pub id: i64,
    pub project_path: String,
    pub question: String,
    pub answer: String,
    pub status: String,
    pub total_support: i64,
    pub last_observed_at: Option<i64>,
    pub answer_refreshed_at: Option<i64>,
    pub source_candidate_ids: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Serialize, Clone)]
pub struct PrimerCandidate {
    pub id: i64,
    pub project_path: String,
    pub question: String,
    pub session_id: String,
    pub source_compartment_start: Option<i64>,
    pub source_compartment_end: Option<i64>,
    pub source_message_time: i64,
    pub created_at: i64,
}

#[derive(Debug, Serialize, Clone)]
pub struct MuralManifest {
    pub project_path: String,
    pub image: Vec<u8>,
    pub rendered_at: i64,
    pub token_estimate: i64,
    pub width: i64,
    pub height: i64,
}

#[derive(Debug, Serialize, Clone)]
pub struct CategoryCount {
    pub category: String,
    pub count: i64,
}

// ── Session types ──────────────────────────────────────────────

#[derive(Debug, Serialize, Clone)]
pub struct SessionSummary {
    pub session_id: String,
    pub title: Option<String>,
    pub project_identity: Option<String>,
    pub compartment_count: i64,
    pub fact_count: i64,
    pub note_count: i64,
    pub first_compartment_start: Option<i64>,
    pub last_compartment_end: Option<i64>,
    pub last_response_time: Option<i64>,
    pub last_context_percentage: Option<f64>,
    pub is_subagent: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    Opencode,
    Opencode2,
    Pi,
    Omp,
    Antigravity,
    Broca,
    ClaudeCode,
    Codex,
}

impl Harness {
    fn as_str(self) -> &'static str {
        match self {
            Self::Opencode => "opencode",
            Self::Opencode2 => "opencode2",
            Self::Pi => "pi",
            Self::Omp => "omp",
            Self::Antigravity => "antigravity",
            Self::Broca => "broca",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
        }
    }

    fn has_magic_context_plugin_state(self) -> bool {
        matches!(
            self,
            Self::Opencode | Self::Opencode2 | Self::Pi | Self::Omp | Self::Antigravity
        )
    }

    /// Hosts whose Magic Context state lives only in the Rust module's
    /// store.db, keyed by the host's session id.
    fn mc_state_lives_in_store(self) -> bool {
        matches!(self, Self::ClaudeCode | Self::Codex | Self::Broca)
    }

    /// OpenCode 1.x and 2.x are two store generations of the same product: a
    /// converted session keeps its id, so the plugin's context.db may record a
    /// row under `opencode` while the dashboard lists the same session under
    /// `opencode2` (or vice versa). The other harnesses use disjoint id
    /// shapes, so their ids never alias an OpenCode id.
    fn shares_session_ids_with(self, other: Harness) -> bool {
        matches!(
            (self, other),
            (
                Harness::Opencode | Harness::Opencode2,
                Harness::Opencode | Harness::Opencode2
            )
        )
    }

    fn uses_codex_no_write_cache_model(self) -> bool {
        matches!(self, Self::Codex)
    }

    /// The provider behind a JSONL harness's recorded model. Claude Code only
    /// talks to Anthropic models; Codex can be pointed at other providers and
    /// its events do not name one, so it reports the model alone.
    fn jsonl_provider(self) -> Option<&'static str> {
        matches!(self, Self::ClaudeCode).then_some("anthropic")
    }
}

impl std::str::FromStr for Harness {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "opencode" => Ok(Self::Opencode),
            "opencode2" => Ok(Self::Opencode2),
            "pi" => Ok(Self::Pi),
            "omp" => Ok(Self::Omp),
            "antigravity" | "agy" => Ok(Self::Antigravity),
            "broca" => Ok(Self::Broca),
            "claude_code" | "claude-code" | "claudecode" | "cc" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            other => Err(format!("unknown harness: {other}")),
        }
    }
}

type SessionIdentityMap = HashMap<(Harness, String), String>;

fn load_session_identity_map() -> SessionIdentityMap {
    let Some(db_path) = resolve_db_path() else {
        return HashMap::new();
    };
    let Ok(conn) = open_readonly(&db_path) else {
        return HashMap::new();
    };
    load_session_identity_map_from_conn(&conn)
}

fn load_session_identity_map_from_conn(conn: &Connection) -> SessionIdentityMap {
    let mut map = HashMap::new();
    if !table_exists(conn, "session_projects") {
        return map;
    }
    let Ok(mut stmt) =
        conn.prepare("SELECT session_id, harness, project_path FROM session_projects")
    else {
        return map;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    }) else {
        return map;
    };
    for row in rows.flatten() {
        let (session_id, harness_raw, identity) = row;
        let Ok(harness) = harness_raw.parse::<Harness>() else {
            continue;
        };
        map.insert((harness, session_id), identity);
    }
    map
}

fn lookup_session_identity(
    identities: &SessionIdentityMap,
    harness: Harness,
    session_id: &str,
) -> String {
    if let Some(identity) = identities.get(&(harness, session_id.to_string())) {
        return identity.clone();
    }

    // A session recorded under the wrong compatible harness still needs its project
    // on dashboard rows. Compare the complete ID so short-prefix collisions remain
    // isolated by the persisted (harness, session_id) primary key.
    identities
        .iter()
        .find_map(|((_, stored_id), identity)| (stored_id == session_id).then(|| identity.clone()))
        .unwrap_or_default()
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct SessionFilter {
    pub harness: Option<Harness>,
    pub project_identity: Option<String>,
    pub search: Option<String>,
    /// `Some(true)` = subagents only, `Some(false)` = primary sessions only,
    /// `None` = no filter (return both). The dashboard "Subagents" toggle
    /// sends `Some(false)` when unchecked so subagents are filtered server-side.
    pub is_subagent: Option<bool>,
    pub offset: Option<u32>,
    pub limit: Option<u32>,
}

#[derive(Debug, Serialize, Clone)]
pub struct SessionRow {
    pub harness: Harness,
    pub session_id: String,
    pub title: String,
    pub project_identity: String,
    pub project_display: String,
    pub last_activity_ms: i64,
    pub is_subagent: bool,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct SessionScanCondition {
    pub code: String,
    pub message: String,
}

fn opencode_db_missing_condition(resolution: &OpenCodeDbResolution) -> SessionScanCondition {
    SessionScanCondition {
        code: "opencode_db_missing".to_string(),
        message: opencode_db_missing_message(resolution),
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct PagedSessions {
    pub rows: Vec<SessionRow>,
    pub total: u32,
    pub has_more: bool,
    pub conditions: Vec<SessionScanCondition>,
}

#[derive(Debug, Serialize, Clone)]
pub struct SessionMessageRow {
    pub message_id: String,
    pub timestamp_ms: i64,
    pub role: String,
    pub text_preview: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct SessionDetail {
    pub harness: Harness,
    pub session_id: String,
    pub title: String,
    pub project_identity: String,
    pub project_display: String,
    pub project_path: Option<String>,
    pub opencode_session_json: Option<serde_json::Value>,
    pub pi_jsonl_path: Option<String>,
    /// Cheap row counts so badges can render without paying the cost of the
    /// underlying lists. Messages are pulled lazily by `get_session_messages`
    /// when the user activates the Messages tab; cache events by
    /// `get_session_cache_events` for the Cache tab. Both can be tens of
    /// thousands of rows for a long-running session and dominate IPC time.
    pub messages_count: i64,
    pub cache_events_count: i64,
    pub historian_runs: i64,
    pub compartments: Vec<Compartment>,
    pub facts: Vec<SessionFact>,
    pub notes: Vec<Note>,
    pub meta: Option<SessionMetaRow>,
    pub token_breakdown: Option<ContextTokenBreakdown>,
    pub pi_compaction_entries: Vec<pi_sessions::PiCompactionEntry>,
}

#[derive(Debug, Serialize, Clone)]
pub struct ProjectRow {
    pub identity: String,
    pub display_name: String,
    pub primary_path: String,
    pub harnesses: Vec<Harness>,
    pub session_count: u32,
}

/// Overview row for the Projects card grid. Session-derived (built from the same
/// `list_all_sessions` truth the Sessions tab uses, so counts/harnesses/last-active
/// match exactly on drill-in), enriched with the project's memory count and its
/// workspace membership.
#[derive(Debug, Serialize, Clone)]
pub struct ProjectCard {
    pub identity: String,
    pub display_name: String,
    pub primary_path: String,
    pub harnesses: Vec<Harness>,
    /// Primary (non-subagent) session count — what a user thinks of as "sessions".
    pub session_count: u32,
    pub memory_count: i64,
    /// The workspace this project belongs to, if any (members belong to ≤1).
    pub workspace_name: Option<String>,
    /// Newest primary-session activity; the grid sorts by this descending.
    pub last_activity_ms: i64,
    /// True for the user's home directory, which cannot join a workspace
    /// (workspaces exist to keep unrelated repos apart; home is where they all
    /// live). Surfaced so the UI can explain the refusal instead of letting the
    /// save fail.
    pub is_home_project: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct Compartment {
    pub id: i64,
    pub session_id: String,
    pub sequence: i64,
    pub start_message: i64,
    pub end_message: i64,
    pub start_message_id: Option<String>,
    pub end_message_id: Option<String>,
    pub title: String,
    pub content: String,
    pub created_at: i64,
    /// Epoch milliseconds from the OpenCode message table or Pi/OMP JSONL entry
    /// matched by start_message_id.
    pub start_time: Option<i64>,
    /// Epoch milliseconds from the OpenCode message table or Pi/OMP JSONL entry
    /// matched by end_message_id.
    pub end_time: Option<i64>,
    /// v2 decay-rate score (1–100). Higher = decays into lower render tiers
    /// more slowly. Default 50.
    pub importance: i64,
    /// v2 episode classification — may be comma-joined (e.g. "design,bug").
    /// `None` for legacy rows.
    pub episode_type: Option<String>,
    /// v2 paraphrase tiers (P1 verbose → P4 anchor-only). `None`/empty for
    /// legacy rows that predate the tiered format.
    pub p1: Option<String>,
    pub p2: Option<String>,
    pub p3: Option<String>,
    pub p4: Option<String>,
    /// 1 = legacy pre-v2 compartment (renders degraded, no real tiers);
    /// 0 = v2 tiered compartment.
    pub legacy: i64,
}

#[derive(Debug, Serialize, Clone)]
pub struct SessionFact {
    pub id: i64,
    pub session_id: String,
    pub category: String,
    pub content: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Serialize, Clone)]
pub struct Note {
    pub id: i64,
    #[serde(rename = "type")]
    pub note_type: String,
    pub status: String,
    pub content: String,
    pub session_id: Option<String>,
    pub project_path: Option<String>,
    pub surface_condition: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_checked_at: Option<i64>,
    pub ready_at: Option<i64>,
    pub ready_reason: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct SessionMetaRow {
    pub session_id: String,
    pub last_response_time: Option<i64>,
    pub cache_ttl: Option<String>,
    pub counter: i64,
    pub last_nudge_tokens: i64,
    pub last_nudge_band: String,
    pub is_subagent: bool,
    pub last_context_percentage: f64,
    pub last_input_tokens: i64,
    pub compartment_in_progress: bool,
    pub system_prompt_hash: String,
    pub memory_block_count: i64,
    pub new_work_tokens: i64,
    pub total_input_tokens: i64,
}

#[derive(Debug, Serialize, Clone)]
pub struct SubagentTotals {
    pub subagent: String,
    pub invocations: i64,
    pub total_input: i64,
    pub total_output: i64,
    pub total_cache_read: i64,
    pub total_cache_write: i64,
}

// ── Dreamer types ──────────────────────────────────────────────

/// Dreamer v2 per-task schedule state (one row per project+task). Replaces the
/// retired project-level `dream_queue`. Read-only in the dashboard: manual runs
/// happen via `/ctx-dream` in the harness; the dashboard only reflects state.
#[derive(Debug, Serialize, Clone)]
pub struct TaskScheduleEntry {
    pub project_path: String,
    pub task: String,
    pub last_run_at: Option<i64>,
    pub next_due_at: Option<i64>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub retry_count: i64,
}

#[derive(Debug, Serialize, Clone)]
pub struct DreamStateEntry {
    pub key: String,
    pub value: String,
}

/// One dreamer task's scheduled state for a project, as the dashboard project
/// card renders it. `schedule` is the active reconciled cron (the plugin writes
/// it each sweep from the effective merged config).
#[derive(Debug, Serialize, Clone)]
pub struct DreamerProjectTask {
    pub task: String,
    pub schedule: Option<String>,
    pub last_run_at: Option<i64>,
    pub next_due_at: Option<i64>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub retry_count: i64,
}

/// A tracked project for the dreamer page: its identity + friendly label, the
/// worktree directory used to read/write a per-project config (when resolvable),
/// whether it carries a per-project `dreamer` override (vs inheriting global),
/// and the per-task schedule state.
#[derive(Debug, Serialize, Clone)]
pub struct DreamerProject {
    pub identity: String,
    pub label: String,
    pub worktree: Option<String>,
    pub config_path: Option<String>,
    pub has_project_config: bool,
    pub tasks: Vec<DreamerProjectTask>,
}

#[derive(Debug, Serialize, Clone)]
pub struct DreamRun {
    pub id: i64,
    pub project_path: String,
    pub started_at: i64,
    pub finished_at: i64,
    pub holder_id: String,
    pub tasks_json: serde_json::Value,
    pub tasks_succeeded: i64,
    pub tasks_failed: i64,
    pub smart_notes_surfaced: i64,
    pub smart_notes_pending: i64,
    pub memory_changes_json: Option<serde_json::Value>,
    /// Dreamer child session that produced this run (Dreamer v2). Scopes the
    /// token join so concurrent same-name cross-project runs don't cross-sum.
    /// None for legacy rows written before the column existed.
    #[serde(skip)]
    pub parent_session_id: Option<String>,
}

// ── Note types ────────────────────────────────────────────────
// Unified Note struct replaces SessionNote and SmartNote
// Both session notes (type='session') and smart notes (type='smart') are stored in the notes table

// ── Context Token Breakdown ───────────────────────────────────

#[derive(Debug, Serialize, Clone)]
pub struct ContextTokenBreakdown {
    pub total_input_tokens: i64,
    pub system_prompt_tokens: i64,
    pub compartment_tokens: i64,
    pub fact_tokens: i64,
    pub memory_tokens: i64,
    pub conversation_tokens: i64, // total - compartments - facts - memories - system_prompt
    pub compartment_count: i64,
    pub fact_count: i64,
    pub memory_count: i64,
}

// ── Cache diagnostics ─────────────────────────────────────────

#[derive(Debug, Serialize, Clone)]
pub struct DbCacheEvent {
    pub harness: Harness,
    pub message_id: String,
    pub session_id: String,
    pub timestamp: i64,
    pub input_tokens: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cache_reported: bool,
    pub total_tokens: i64,
    pub hit_ratio: f64,
    pub severity: String,
    pub cause: Option<String>,
    pub agent: Option<String>,
    pub finish: Option<String>,
    #[serde(skip)]
    native_turn_id: Option<String>,
    pub turn_id: String,
    pub is_turn_start: bool,
    // The model's context window for this session (tokens), so the timeline can
    // scale each bar as prompt/context_limit. Resolved from the plugin's
    // last_usage_context_limit; falls back to the session's own max prompt
    // (auto-scale) when the plugin never recorded a limit for the session.
    pub context_limit: i64,
    // True when `context_limit` is the max-prompt FALLBACK (the plugin never
    // recorded a real limit for this session) rather than a recorded value. The
    // fallback is computed over whatever event batch reached this function, so on
    // the live incremental (since-based) fetch it CLIMBS as the session grows
    // (each delta's max ≈ the current prompt). The frontend must collapse these
    // to a single stable per-session value before scaling/segmenting, or the
    // timeline fragments into one box per step.
    pub context_limit_estimated: bool,
    // True when the prompt shrank meaningfully vs the previous step. In a
    // session whose context Magic Context manages (`context_reduced_by_mc`)
    // that is Magic Context reclaiming context (execute-pass drops,
    // comparting), and `cause` carries the reason it recorded. Elsewhere the
    // shrink is not Magic Context's and no Magic Context cause is attached.
    pub is_drop: bool,
    // True when Magic Context manages this session's context, so a drop here
    // is Magic Context's own reclaim. This differs from
    // `SessionCacheStats::managed`, which only decides whether the Cache list
    // shows the session by default (every Broca session is "managed" in that
    // sense, though Magic Context does not manage a Broca run's context unless
    // store.db holds state for it).
    pub context_reduced_by_mc: bool,
    // On a drop, whether the request actually sent got smaller than the
    // previous step's. `None` unless the source records the request size for
    // both steps (today only Broca, from `model_attempt_finished`).
    pub drop_request_size: Option<DropRequestSize>,
    // Bytes of the request body sent for this step, when the source records it.
    #[serde(skip)]
    request_body_len: Option<i64>,
    // True when the row sums several provider requests (a whole Broca run)
    // instead of describing one request. `hit_ratio` is then the run's total
    // cached share and `severity` is "aggregate", never a cache-health verdict.
    pub aggregate: bool,
    // True for the first row of a session: its opening request had nothing to
    // read from the cache, so a low share there is not a miss.
    pub cold_start: bool,
    // False when the source omitted the cache-write count altogether, so the
    // view can say "not reported" instead of showing a zero it never received.
    pub cache_write_reported: bool,
    // The provider and model that served this request (or, for a Broca run
    // aggregate, the run's last billing segment), when the source records
    // them. The timeline header shows the session's latest model from these.
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// How a dropped step's sent request compared in size with the previous
/// step's. A token drop on a request that did not get smaller came from how
/// the provider counted tokens, not from anything removed from the request.
#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DropRequestSize {
    /// The request was the same size or larger.
    NotSmaller,
    /// The request got smaller.
    Smaller,
}

#[derive(Debug, Serialize, Clone)]
pub struct SessionCacheStats {
    pub harness: Harness,
    pub session_id: String,
    pub event_count: usize,
    pub total_cache_read: i64,
    pub total_cache_write: i64,
    pub total_input: i64,
    pub hit_ratio: f64,
    pub last_timestamp: String,
    pub last_activity_ms: i64,
    pub bust_count: usize,
    pub managed: bool,
    pub is_subagent: bool,
    pub title: Option<String>,
    /// Set when this session's `last_activity_ms` cannot follow a turn in
    /// progress; the Cache tab shows it so a list that stops moving mid-turn
    /// is explained rather than silent.
    pub activity_note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RawDbCacheEvent {
    harness: Harness,
    message_id: String,
    session_id: String,
    timestamp: i64,
    input_tokens: i64,
    cache_read: i64,
    cache_write: i64,
    cache_reported: bool,
    total_tokens: i64,
    agent: Option<String>,
    finish: Option<String>,
    /// OpenCode's native turn key. Every assistant step spawned by one user
    /// message carries that user message's `parentID`.
    native_turn_id: Option<String>,
    context_limit: Option<i64>,
    provider: Option<String>,
    model: Option<String>,
    /// Set only for Broca rows. See `BrocaRow`.
    broca: Option<BrocaRow>,
}

/// What a Broca row is beyond its usage.
///
/// A Broca row is either one model step (provider request) read from the
/// session's WAL, or a whole finished run from `run-index.db` `export_facts`,
/// whose `segment_json.usage` is the sum of every step in the run's agent
/// loop. A run total is never comparable request-against-request, so the
/// cache view shows it as one aggregate row instead of a STABLE/BUST step.
/// Step rows are classified like OpenCode steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BrocaRow {
    /// True for a whole-run total, false for one model step.
    aggregate: bool,
    /// True when the row opens its Broca session: the session's first run as a
    /// total, or the first step of that first run. Its request could not have
    /// read the cache.
    first_in_session: bool,
    /// True when the row's usage carried `cache_write_tokens`. Broca omits the
    /// key when the provider did not report cache writes (measured in the live
    /// store on 2026-09-25: only Anthropic facts carried it), which is
    /// different from a reported zero.
    cache_write_reported: bool,
    /// Bytes of the request body sent for this step's last provider attempt,
    /// from the WAL's `model_attempt_finished.request_body_len`. `None` for a
    /// run total and for a step whose attempt size was not recorded.
    request_body_len: Option<i64>,
}

#[derive(Debug, Clone)]
struct TransformDecisionCause {
    decision: String,
    materialize_reason: Option<String>,
    emergency: bool,
}

const MC_TRANSFORM_FAILED_OPEN_CAUSE: &str = "mc_transform_failed_open";
const UNATTRIBUTED_CACHE_BUST_CAUSE: &str = "Unattributed cache bust";

/// Estimate tokens using ~4 chars per token (CHARS_PER_TOKEN_ESTIMATE = 4)
fn estimate_tokens(chars: i64) -> i64 {
    (chars + 3) / 4 // Round up
}

/// Markdown heading overhead for compartments (approximate: `## start-end · title`).
const COMPARTMENT_HEADING_OVERHEAD: i64 = 24;

/// Extract the `<session-history>…</session-history>` block (inclusive of the
/// tags) from a rendered m[0] snapshot. Returns `None` if the block is absent
/// (e.g. a snapshot that predates materialization). This is the real on-wire
/// decayed compartment render, used to size the Compartments token bucket.
fn extract_session_history_slice(m0_text: &str) -> Option<String> {
    const OPEN: &str = "<session-history>";
    const CLOSE: &str = "</session-history>";
    let start = m0_text.find(OPEN)?;
    let end = m0_text[start..].find(CLOSE)? + start + CLOSE.len();
    Some(m0_text[start..end].to_string())
}

/// Extract the m[1] block containing compartments published since the last fold.
fn extract_new_compartments_slice(m1_text: &str) -> Option<String> {
    const OPEN: &str = "<new-compartments>";
    const CLOSE: &str = "</new-compartments>";
    let start = m1_text.find(OPEN)?;
    let end = m1_text[start..].find(CLOSE)? + start + CLOSE.len();
    Some(m1_text[start..end].to_string())
}

pub fn get_context_token_breakdown(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<ContextTokenBreakdown>, rusqlite::Error> {
    // Get total input tokens and system prompt tokens from session_meta
    let (total_input_tokens, system_prompt_tokens): (i64, i64) = conn
        .query_row(
            "SELECT COALESCE(last_input_tokens, 0), COALESCE(system_prompt_tokens, 0) FROM session_meta WHERE session_id = ?1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((0, 0));

    // If no input tokens recorded, return None (no data available)
    if total_input_tokens == 0 {
        return Ok(None);
    }

    // Compartment count (for display) — always the real row count.
    let compartment_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM compartments WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .unwrap_or(0);

    // v2: compartments are DECAY-RENDERED — most render at a lower tier
    // (p2/p3/p4) or drop past the archive boundary, so the actual injected
    // <session-history> is far smaller than Σ(full p1 content). The true
    // on-wire size is the <session-history> slice of the persisted m[0]
    // snapshot (cached_m0_bytes). Measuring Σp1 instead overcounts the
    // Compartments bucket AND starves Conversation toward 0. Mirrors the
    // plugin sidebar fix (rpc-handlers.ts).
    let (m0_bytes, m1_bytes): (Option<Vec<u8>>, Option<Vec<u8>>) = conn
        .query_row(
            "SELECT cached_m0_bytes, cached_m1_bytes FROM session_meta WHERE session_id = ?1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((None, None));
    let m0_history = m0_bytes
        .as_ref()
        .and_then(|b| String::from_utf8(b.clone()).ok())
        .and_then(|text| extract_session_history_slice(&text));
    let m1_compartments = m1_bytes
        .as_ref()
        .and_then(|b| String::from_utf8(b.clone()).ok())
        .and_then(|text| extract_new_compartments_slice(&text));
    let compartment_tokens = match (m0_history, m1_compartments) {
        (Some(history), new_compartments) => {
            estimate_tokens(history.len() as i64)
                + new_compartments.map_or(0, |block| estimate_tokens(block.len() as i64))
        }
        (None, _) => {
            // No materialized m[0] yet (brand-new / pre-first-materialization).
            // Fall back to the Σp1 estimate so the bucket isn't blank on a cold
            // session; it self-corrects to the decayed size on first render.
            estimate_tokens(
                conn.query_row(
                    "SELECT COALESCE(SUM(LENGTH(title) + LENGTH(content) + ?2), 0)
                 FROM compartments WHERE session_id = ?1",
                    rusqlite::params![session_id, COMPARTMENT_HEADING_OVERHEAD],
                    |r| r.get(0),
                )
                .unwrap_or(0),
            )
        }
    };

    // v2: facts are retired as a render source (promoted to memories), so they
    // contribute 0 render tokens. fact_count stays available for display from
    // the vestigial session_facts table, but fact_chars is 0.
    let fact_chars: i64 = 0;
    let fact_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session_facts WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .unwrap_or(0);

    // Get memory block cache (rendered XML) and count from session_meta
    let (memory_cache_str, memory_count): (Option<String>, i64) = conn
        .query_row(
            "SELECT memory_block_cache, COALESCE(memory_block_count, 0) FROM session_meta WHERE session_id = ?1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((None, 0));

    let memory_chars = memory_cache_str
        .as_ref()
        .filter(|s| !s.is_empty())
        .map(|s| s.len() as i64)
        .unwrap_or(0);

    // Estimate tokens
    let fact_tokens = estimate_tokens(fact_chars);
    let memory_tokens = estimate_tokens(memory_chars);

    // Conversation tokens = total - all known sections
    let known_tokens = system_prompt_tokens + compartment_tokens + fact_tokens + memory_tokens;
    let conversation_tokens = if total_input_tokens > known_tokens {
        total_input_tokens - known_tokens
    } else {
        0
    };

    Ok(Some(ContextTokenBreakdown {
        total_input_tokens,
        system_prompt_tokens,
        compartment_tokens,
        fact_tokens,
        memory_tokens,
        conversation_tokens,
        compartment_count,
        fact_count,
        memory_count,
    }))
}

// ── Database health ───────────────────────────────────────────

#[derive(Debug, Serialize, Clone)]
pub struct DbHealth {
    pub exists: bool,
    pub path: String,
    pub size_bytes: u64,
    pub wal_size_bytes: u64,
    pub table_counts: Vec<TableCount>,
}

#[derive(Debug, Serialize, Clone)]
pub struct TableCount {
    pub table_name: String,
    pub row_count: i64,
}

// ── Helpers ───────────────────────────────────────────────────

/// Match the plugin's `computeNormalizedHash` (`normalize-hash.ts`): lowercase,
/// replace every JS `\s+` run with one space, trim, then MD5 hex. The whitespace
/// set must be JavaScript's, not Rust's `char::is_whitespace`: the two disagree on
/// U+0085 (Rust only) and U+FEFF (JS only), and any disagreement gives the same
/// memory two hashes, which defeats the `UNIQUE(project_path, category,
/// normalized_hash)` dedup the plugin relies on.
fn normalize_hash(content: &str) -> String {
    let lowered = content.to_lowercase();
    let normalized = lowered
        .split(is_js_whitespace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let digest = md5::compute(normalized.as_bytes());
    format!("{:032x}", digest)
}

/// The characters matched by a JavaScript regex `\s`: ECMAScript WhiteSpace
/// (including U+FEFF and the Unicode `Zs` spaces) plus LineTerminator.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

#[cfg(test)]
mod normalize_hash_tests {
    use super::normalize_hash;

    #[test]
    fn memory_hash_uses_the_plugin_whitespace_set() {
        // Expected digests come from the plugin's own code path:
        // createHash("md5").update(s.toLowerCase().replace(/\s+/g, " ").trim()).
        // U+0085 is not JS whitespace, so it stays inside the word.
        assert_eq!(
            normalize_hash("a\u{0085}b"),
            "7337d246dc3bfd7109e19d37193e7f19"
        );
        // U+FEFF is JS whitespace: it collapses and trims away.
        assert_eq!(
            normalize_hash("\u{FEFF}User  Prefers\u{00A0}Bun\u{FEFF}"),
            "c35b4c1bcc1a2fabeb3e9efa7bac6597"
        );
        assert_eq!(
            normalize_hash("x\u{2028}y\u{3000}z\t"),
            "a0971f3c1fc2d4c967b3cd362cc29f48"
        );
    }
}

fn format_timestamp_iso(timestamp: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(timestamp)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| timestamp.to_string())
}

fn transform_decision_reason_label(reason: &str) -> Option<&'static str> {
    match reason {
        "system_hash" => Some("System prompt change"),
        "model_change" => Some("Model change"),
        "project_memory_epoch" => Some("Memory change"),
        "ttl_idle" => Some("Idle cache refresh"),
        "explicit_flush" => Some("Manual flush"),
        "max_mutation_id" => Some("History edit"),
        "first_render" => Some("First render"),
        "pressure_refold" => Some("Compaction pressure"),
        "upgrade_state" => Some("Session upgrade"),
        "cached_m1_missing" => Some("Cache rebuild"),
        "m1_delta" => Some("M1 delta"),
        "ttl_expiry" => Some("TTL expiry"),
        "epoch_change" => Some("Epoch change"),
        "coverage_fold" => Some("Coverage fold"),
        "profile_transition" => Some("Profile transition"),
        "tag_identity_repair" => Some("Tag identity repair"),
        "latest_turn_thinking_removed" => Some("Rejected thinking removed"),
        _ => None,
    }
}

/// Every reason the plugin records when Magic Context rebuilds the prompt
/// (`canonicalReasons` in
/// `packages/plugin/src/features/magic-context/transform-decision-log.ts`).
/// TypeScript passes are normalized to this list before they are written;
/// Rust passes write the module's own reason as-is.
const MAGIC_CONTEXT_REBUILD_REASONS: &[&str] = &[
    "system_hash",
    "model_change",
    "project_memory_epoch",
    "ttl_idle",
    "explicit_flush",
    "user_flush",
    "fit_retry",
    "pending_materialization",
    "variant_change",
    "recomp",
    "boundary_repair",
    "host_history_change",
    "thinking_hold",
    "mutation_drift",
    "max_mutation_id",
    "first_render",
    "pressure_refold",
    "upgrade_state",
    "cached_m1_missing",
    "project_change",
    "compartment_render_epoch",
    "m1_delta",
    "ttl_expiry",
    "epoch_change",
    "coverage_fold",
    "profile_transition",
    "host_compaction",
    "tag_identity_repair",
    "latest_turn_thinking_removed",
];

/// Prefix the plugin writes when the host stops replaying its frozen
/// last-known-good request and serves new bytes instead. The rest of the value
/// names why, and `first_changed=` names the first block that differs.
const LKG_FROZEN_RELEASE_PREFIX: &str = "lkg_frozen_release:";

/// Whether a recorded pass changed what the provider was sent, so that its
/// reason can explain a cache loss on the same request.
///
/// Every Rust-mode pass writes a row, including passes that served the bytes
/// the provider already had: a SOFT+ replay (recorded as `defer` with no
/// reason), a raw pass-through (`passthrough`, reason `pending_rewrite`), or
/// a full-sync request. Those rows explain nothing. A row explains a loss when
/// the pass rebuilt the prompt (`execute`), when it names one of Magic
/// Context's rebuild reasons (a TypeScript pass writes a row only when it
/// changed the prompt, and a `system_hash` row marks a system prompt change
/// whatever the pass served), or when the host released its frozen replay and
/// a block actually changed.
fn transform_decision_changed_prompt(decision: &TransformDecisionCause) -> bool {
    if decision.decision == "execute" {
        return true;
    }
    let Some(reason) = decision.materialize_reason.as_deref() else {
        return false;
    };
    if let Some(release) = reason.strip_prefix(LKG_FROZEN_RELEASE_PREFIX) {
        return !release
            .split(';')
            .any(|field| field == "first_changed=none");
    }
    MAGIC_CONTEXT_REBUILD_REASONS.contains(&reason)
}

fn transform_decision_cause(decision: Option<&TransformDecisionCause>) -> Option<String> {
    let decision = decision?;
    if decision.decision == "error" {
        return Some(MC_TRANSFORM_FAILED_OPEN_CAUSE.to_string());
    }
    if decision.emergency {
        return Some("Compaction pressure".to_string());
    }
    if !transform_decision_changed_prompt(decision) {
        return None;
    }
    if let Some(reason) = decision.materialize_reason.as_deref() {
        return Some(
            transform_decision_reason_label(reason)
                .unwrap_or(reason)
                .to_string(),
        );
    }
    if decision.decision == "execute" {
        return Some("Execute pass (reclaimed tool output)".to_string());
    }
    None
}

/// A cache loss right after a warm read, on a request whose prompt did not
/// shrink and that Magic Context recorded no change to. The label states that
/// evidence; it does not claim Magic Context could not have been involved.
const PROVIDER_CACHE_MISS_CAUSE: &str = "Provider cache miss (no change recorded by Magic Context)";

const MINUTE_MS: i64 = 60_000;

/// How long a provider keeps a cached prompt prefix after its last use, as the
/// shortest and longest lifetime the evidence allows. A known TTL has both
/// ends equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CacheLifetime {
    shortest_ms: i64,
    longest_ms: i64,
}

/// Prompt-cache lifetimes stated in provider documentation, used when the
/// session records no TTL of its own. A provider has a row only when its
/// documentation states both the shortest and the longest lifetime; without a
/// row, a session with no recorded TTL gets no provider-side label.
const DOCUMENTED_CACHE_LIFETIMES: &[(&str, CacheLifetime)] = &[(
    // "By default, the cache has a 5-minute lifetime" and the "1-hour cache
    // duration" is the longer option:
    // https://platform.claude.com/docs/en/build-with-claude/prompt-caching
    "anthropic",
    CacheLifetime {
        shortest_ms: 5 * MINUTE_MS,
        longest_ms: 60 * MINUTE_MS,
    },
)];

/// Parse the TTL Magic Context recorded for a session (`session_meta.cache_ttl`)
/// the way the plugin's `parseCacheTtl` does (`scheduler.ts`): `<n>s`, `<n>m`,
/// `<n>h`, or bare milliseconds. `never` means a keep-warm setup that Magic
/// Context does not time, so like an unreadable value it gives no TTL.
fn parse_recorded_cache_ttl_ms(ttl: &str) -> Option<i64> {
    let ttl = ttl.trim();
    let digits_end = ttl.find(|c: char| !c.is_ascii_digit()).unwrap_or(ttl.len());
    let value: i64 = ttl[..digits_end].parse().ok()?;
    let unit_ms = match &ttl[digits_end..] {
        "" => 1,
        "s" => 1_000,
        "m" => MINUTE_MS,
        "h" => 60 * MINUTE_MS,
        _ => return None,
    };
    value.checked_mul(unit_ms).filter(|ms| *ms > 0)
}

/// The cache lifetime a request could rely on: the TTL Magic Context recorded
/// for the session when it is a duration, otherwise the serving provider's
/// documented range, otherwise unknown.
fn cache_lifetime(recorded_ttl: Option<&str>, provider: Option<&str>) -> Option<CacheLifetime> {
    if let Some(ttl_ms) = recorded_ttl.and_then(parse_recorded_cache_ttl_ms) {
        return Some(CacheLifetime {
            shortest_ms: ttl_ms,
            longest_ms: ttl_ms,
        });
    }
    let provider = provider?;
    DOCUMENTED_CACHE_LIFETIMES
        .iter()
        .find(|(name, _)| *name == provider)
        .map(|(_, lifetime)| *lifetime)
}

/// Smallest read shortfall that counts, from the meter rule in
/// `packages/plugin/scripts/analyze-cache-busts.ts` (`epsilon`).
const METER_EPSILON_MIN_TOKENS: i64 = 64;

/// The provider read far less than the previous request's prompt, by the meter
/// rule `analyze-cache-busts.ts` applies: the comparable read is below the
/// previous prompt total minus `max(64, previous uncached input)`. A provider
/// with explicit cache writes (Anthropic) counts the request's uncached input
/// as comparable; an implicit-prefix cache (OpenAI, Gemini) counts only the
/// cached read, because its uncached input includes the rewritten prefix.
fn meter_reports_short_read(
    previous: &DbCacheEvent,
    current: &DbCacheEvent,
    explicit_cache_writes: bool,
) -> bool {
    let comparable_read = if explicit_cache_writes {
        current.cache_read + current.input_tokens
    } else {
        current.cache_read
    };
    comparable_read < meter_floor(previous)
}

/// The previous request's prompt total minus the meter's allowance
/// `max(64, previous uncached input)`.
fn meter_floor(previous: &DbCacheEvent) -> i64 {
    let previous_total = previous.input_tokens + previous.cache_read + previous.cache_write;
    previous_total - METER_EPSILON_MIN_TOKENS.max(previous.input_tokens)
}

/// The request's whole prompt is no smaller than the previous one, within the
/// same allowance the meter uses. A prompt that shrank proves the request
/// itself changed (Magic Context or the host removed something), so its cache
/// loss cannot be put on the provider alone.
fn prompt_did_not_shrink(previous: &DbCacheEvent, current: &DbCacheEvent) -> bool {
    current.input_tokens + current.cache_read + current.cache_write >= meter_floor(previous)
}

/// "N min" below two hours, "H h M min" above, rounded down to the minute.
fn format_idle_gap(gap_ms: i64) -> String {
    let minutes = gap_ms / MINUTE_MS;
    if minutes < 120 {
        return format!("{minutes} min");
    }
    let (hours, rest) = (minutes / 60, minutes % 60);
    if rest == 0 {
        format!("{hours} h")
    } else {
        format!("{hours} h {rest} min")
    }
}

/// Name a cache loss that happened on the provider's side, for a request whose
/// prompt Magic Context recorded no change to. Callers check recorded Magic
/// Context causes first; this only fills the gap they leave.
///
/// - The gap since the previous request is longer than the longest lifetime:
///   the cache expired while the session sat idle.
/// - The gap is shorter than the shortest lifetime, the previous request read
///   from the cache, this one read far less, and its prompt did not shrink:
///   the provider did not reuse a cache that was still alive. A prompt that
///   shrank changed the request, so it gets no provider-side label.
/// - Between the two, either is possible, so no label is given.
fn provider_side_cause(
    previous: &DbCacheEvent,
    current: &DbCacheEvent,
    lifetime: Option<CacheLifetime>,
    explicit_cache_writes: bool,
) -> Option<String> {
    let lifetime = lifetime?;
    let gap_ms = current.timestamp - previous.timestamp;
    if gap_ms > lifetime.longest_ms {
        return Some(format!(
            "Cache expired after {} idle",
            format_idle_gap(gap_ms)
        ));
    }
    if gap_ms >= 0
        && gap_ms < lifetime.shortest_ms
        && previous.cache_read > 0
        && meter_reports_short_read(previous, current, explicit_cache_writes)
        && prompt_did_not_shrink(previous, current)
    {
        return Some(PROVIDER_CACHE_MISS_CAUSE.to_string());
    }
    None
}

pub fn load_raw_db_cache_events(
    limit: usize,
    since_timestamp: Option<i64>,
) -> Result<Vec<RawDbCacheEvent>, rusqlite::Error> {
    let Some(opencode_db_path) = resolve_opencode_db_path() else {
        return Ok(Vec::new());
    };

    let (conn, sessions) = open_opencode_sessions(&opencode_db_path)?;
    let mut events = Vec::new();
    for &generation in &sessions.generations {
        events.extend(load_raw_db_cache_events_for_generation(
            &conn,
            &sessions,
            generation,
            limit,
            since_timestamp,
        )?);
    }
    events.sort_by_key(|event| std::cmp::Reverse(event.timestamp));
    events.truncate(limit.saturating_mul(10));
    Ok(events)
}

fn load_raw_db_cache_events_for_generation(
    conn: &Connection,
    sessions: &OpenCodeSessions,
    generation: OpenCodeStoreGeneration,
    limit: usize,
    since_timestamp: Option<i64>,
) -> Result<Vec<RawDbCacheEvent>, rusqlite::Error> {
    // Per-session windowing: each session gets up to `limit` recent events
    // (so a session-filtered timeline always has full bar coverage), capped
    // globally at `limit * 10` to bound memory across many concurrent sessions.
    // Without this, a 200-event global window split across e.g. 4 active
    // sessions left each session with only ~50 bars on the chart.
    let per_session_limit = limit as i64;
    let global_cap = per_session_limit.saturating_mul(10);

    let (mut sql, params): (String, Vec<Box<dyn rusqlite::types::ToSql>>) = if let Some(since) =
        since_timestamp
    {
        (
            "WITH ranked AS (
                SELECT CAST(m.id AS TEXT) AS msg_id,
                       m.session_id,
                       m.time_created,
                       COALESCE(CAST(json_extract(m.data, '$.tokens.input') AS INTEGER), 0) AS input_tokens,
                       COALESCE(CAST(json_extract(m.data, '$.tokens.cache.read') AS INTEGER), 0) AS cache_read,
                       COALESCE(CAST(json_extract(m.data, '$.tokens.cache.write') AS INTEGER), 0) AS cache_write,
                       COALESCE(CAST(json_extract(m.data, '$.tokens.total') AS INTEGER), 0) AS total_tokens,
                       CAST(json_extract(m.data, '$.agent') AS TEXT) AS agent,
                       CAST(json_extract(m.data, '$.finish') AS TEXT) AS finish,
                       CAST(json_extract(m.data, '$.parentID') AS TEXT) AS native_turn_id,
                       ROW_NUMBER() OVER (PARTITION BY m.session_id ORDER BY m.time_created DESC) AS rn
                FROM message m
                WHERE json_extract(m.data, '$.role') = 'assistant'
                  AND COALESCE(CAST(json_extract(m.data, '$.tokens.total') AS INTEGER), 0) > 0
                  AND m.time_created > ?1
            )
            SELECT msg_id, session_id, time_created, input_tokens, cache_read,
                   cache_write, total_tokens, agent, finish, native_turn_id
            FROM ranked
            WHERE rn <= ?2
            ORDER BY time_created DESC
            LIMIT ?3".to_string(),
            vec![
                Box::new(since) as Box<dyn rusqlite::types::ToSql>,
                Box::new(per_session_limit),
                Box::new(global_cap),
            ],
        )
    } else {
        (
            "WITH ranked AS (
                SELECT CAST(m.id AS TEXT) AS msg_id,
                       m.session_id,
                       m.time_created,
                       COALESCE(CAST(json_extract(m.data, '$.tokens.input') AS INTEGER), 0) AS input_tokens,
                       COALESCE(CAST(json_extract(m.data, '$.tokens.cache.read') AS INTEGER), 0) AS cache_read,
                       COALESCE(CAST(json_extract(m.data, '$.tokens.cache.write') AS INTEGER), 0) AS cache_write,
                       COALESCE(CAST(json_extract(m.data, '$.tokens.total') AS INTEGER), 0) AS total_tokens,
                       CAST(json_extract(m.data, '$.agent') AS TEXT) AS agent,
                       CAST(json_extract(m.data, '$.finish') AS TEXT) AS finish,
                       CAST(json_extract(m.data, '$.parentID') AS TEXT) AS native_turn_id,
                       ROW_NUMBER() OVER (PARTITION BY m.session_id ORDER BY m.time_created DESC) AS rn
                FROM message m
                WHERE json_extract(m.data, '$.role') = 'assistant'
                  AND COALESCE(CAST(json_extract(m.data, '$.tokens.total') AS INTEGER), 0) > 0
            )
            SELECT msg_id, session_id, time_created, input_tokens, cache_read,
                   cache_write, total_tokens, agent, finish, native_turn_id
            FROM ranked
            WHERE rn <= ?1
            ORDER BY time_created DESC
            LIMIT ?2".to_string(),
            vec![
                Box::new(per_session_limit) as Box<dyn rusqlite::types::ToSql>,
                Box::new(global_cap),
            ],
        )
    };

    if generation == OpenCodeStoreGeneration::V1
        && sessions.generations.contains(&OpenCodeStoreGeneration::V2)
    {
        sql = sql.replace(
            "WHERE json_extract(m.data, '$.role') = 'assistant'",
            "WHERE m.session_id NOT IN (SELECT id FROM session_v2) AND json_extract(m.data, '$.role') = 'assistant'",
        );
    }
    let harness = match generation {
        OpenCodeStoreGeneration::V1 => Harness::Opencode,
        OpenCodeStoreGeneration::V2 => {
            const V1_TOTAL: &str =
                "COALESCE(CAST(json_extract(m.data, '$.tokens.total') AS INTEGER), 0)";
            const V2_TOTAL: &str = "(COALESCE(CAST(json_extract(m.data, '$.tokens.input') AS INTEGER), 0) + COALESCE(CAST(json_extract(m.data, '$.tokens.output') AS INTEGER), 0) + COALESCE(CAST(json_extract(m.data, '$.tokens.reasoning') AS INTEGER), 0) + COALESCE(CAST(json_extract(m.data, '$.tokens.cache.read') AS INTEGER), 0) + COALESCE(CAST(json_extract(m.data, '$.tokens.cache.write') AS INTEGER), 0))";
            sql = sql
                .replace("FROM message m", "FROM session_message m")
                .replace(
                    "WHERE json_extract(m.data, '$.role') = 'assistant'",
                    "WHERE m.type = 'assistant'",
                )
                .replace("CAST(json_extract(m.data, '$.parentID') AS TEXT)", "NULL")
                .replace(V1_TOTAL, V2_TOTAL);
            Harness::Opencode2
        }
    };
    let mut stmt = conn.prepare(&sql)?;
    let params_refs: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let rows = stmt.query_map(params_refs.as_slice(), |row| {
        Ok(RawDbCacheEvent {
            harness,
            message_id: row.get(0)?,
            session_id: row.get(1)?,
            timestamp: row.get(2)?,
            input_tokens: row.get(3)?,
            cache_read: row.get(4)?,
            cache_write: row.get(5)?,
            total_tokens: row.get(6)?,
            agent: row.get(7)?,
            finish: row.get(8)?,
            native_turn_id: row.get(9)?,
            context_limit: None,
            provider: None,
            model: None,
            broca: None,
            cache_reported: true,
        })
    })?;

    Ok(rows
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|event| sessions.owns(&event.session_id, generation))
        .collect())
}

/// Load Pi-compatible cache events from JSONL session files. Each native
/// session root keeps its own harness identity while sharing the parser.
pub fn load_raw_pi_cache_events(
    limit: usize,
    since_timestamp: Option<i64>,
) -> Vec<RawDbCacheEvent> {
    let mut all_rows = load_raw_pi_compatible_cache_events(
        Harness::Pi,
        pi_sessions::scan_pi_session_dir(),
        limit,
        since_timestamp,
    );
    all_rows.extend(load_raw_pi_compatible_cache_events(
        Harness::Omp,
        pi_sessions::scan_omp_session_dir(),
        limit,
        since_timestamp,
    ));
    all_rows.sort_by_key(|row| std::cmp::Reverse(row.timestamp));
    all_rows.truncate(limit.saturating_mul(10));
    all_rows
}

/// Pi-compatible assistant messages carry the serving `provider` and `model`
/// on the message object inside the JSONL entry.
fn pi_message_provider_model(entry: &serde_json::Value) -> (Option<String>, Option<String>) {
    let field = |key: &str| {
        entry["message"][key]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    (field("provider"), field("model"))
}

fn load_raw_pi_compatible_cache_events(
    harness: Harness,
    sessions: Vec<pi_sessions::PiSessionMeta>,
    limit: usize,
    since_timestamp: Option<i64>,
) -> Vec<RawDbCacheEvent> {
    let mut all_rows = Vec::new();
    for meta in sessions {
        let Some(detail) = pi_sessions::read_pi_session_detail(&meta.jsonl_path) else {
            continue;
        };
        let mut session_rows: Vec<RawDbCacheEvent> = detail
            .messages
            .iter()
            .filter(|message| message.role == "assistant")
            .filter_map(|message| {
                let usage = message.usage.as_ref()?;
                if usage.total == 0
                    || since_timestamp.is_some_and(|since| message.timestamp_ms <= since)
                {
                    return None;
                }
                let (provider, model) = pi_message_provider_model(&message.raw_json);
                Some(RawDbCacheEvent {
                    harness,
                    message_id: message.entry_id.clone(),
                    session_id: meta.session_id.clone(),
                    timestamp: message.timestamp_ms,
                    input_tokens: usage.input as i64,
                    cache_read: usage.cache_read as i64,
                    cache_write: usage.cache_write as i64,
                    total_tokens: usage.total as i64,
                    agent: None,
                    finish: message.stop_reason.clone(),
                    native_turn_id: None,
                    context_limit: None,
                    provider,
                    model,
                    broca: None,
                    cache_reported: true,
                })
            })
            .collect();
        session_rows.sort_by_key(|row| std::cmp::Reverse(row.timestamp));
        session_rows.truncate(limit);
        all_rows.extend(session_rows);
    }
    all_rows
}

/// Load Antigravity PLANNER_RESPONSE cache readings from transcript JSONL files.
pub fn load_raw_antigravity_cache_events(
    limit: usize,
    since_timestamp: Option<i64>,
) -> Vec<RawDbCacheEvent> {
    let mut all_rows = Vec::new();
    for meta in antigravity_sessions::scan_antigravity_session_dir() {
        let Some(detail) =
            antigravity_sessions::read_antigravity_session_detail(&meta.transcript_path)
        else {
            continue;
        };
        let mut session_rows: Vec<RawDbCacheEvent> = detail
            .cache_events
            .iter()
            .filter(|event| {
                event.input_tokens > 0 || event.cache_read_tokens > 0 || event.output_tokens > 0
            })
            .filter(|event| !since_timestamp.is_some_and(|since| event.timestamp_ms <= since))
            .map(|event| RawDbCacheEvent {
                harness: Harness::Antigravity,
                message_id: event.message_id.clone(),
                session_id: meta.session_id.clone(),
                timestamp: event.timestamp_ms,
                input_tokens: event.input_tokens,
                cache_read: event.cache_read_tokens,
                cache_write: 0,
                cache_reported: true,
                total_tokens: event.total_tokens,
                agent: None,
                finish: event.finish.clone(),
                native_turn_id: None,
                context_limit: None,
                provider: None,
                model: event.model.clone(),
                broca: None,
            })
            .collect();
        session_rows.sort_by_key(|row| std::cmp::Reverse(row.timestamp));
        session_rows.truncate(limit);
        all_rows.extend(session_rows);
    }
    all_rows.sort_by_key(|row| std::cmp::Reverse(row.timestamp));
    all_rows.truncate(limit.saturating_mul(10));
    all_rows
}

fn load_raw_claude_code_cache_events(
    limit: usize,
    since_timestamp: Option<i64>,
) -> Vec<RawDbCacheEvent> {
    load_raw_external_cache_events(
        Harness::ClaudeCode,
        external_cache_sessions::scan_claude_code_session_dir,
        external_cache_sessions::read_claude_code_session_detail,
        limit,
        since_timestamp,
    )
}

fn load_raw_codex_cache_events(limit: usize, since_timestamp: Option<i64>) -> Vec<RawDbCacheEvent> {
    load_raw_external_cache_events(
        Harness::Codex,
        external_cache_sessions::scan_codex_session_dir,
        external_cache_sessions::read_codex_session_detail,
        limit,
        since_timestamp,
    )
}

/// Claude Code and Codex store independent trees, so loading them concurrently
/// keeps the first diagnostics request from waiting for both JSONL parses in turn.
pub fn load_raw_external_cache_events_parallel(
    limit: usize,
    since_timestamp: Option<i64>,
) -> (Vec<RawDbCacheEvent>, Vec<RawDbCacheEvent>) {
    std::thread::scope(|scope| {
        let claude = scope.spawn(|| load_raw_claude_code_cache_events(limit, since_timestamp));
        let codex = scope.spawn(|| load_raw_codex_cache_events(limit, since_timestamp));
        let claude = match claude.join() {
            Ok(rows) => rows,
            Err(payload) => std::panic::resume_unwind(payload),
        };
        let codex = match codex.join() {
            Ok(rows) => rows,
            Err(payload) => std::panic::resume_unwind(payload),
        };
        (claude, codex)
    })
}

fn load_raw_external_cache_events(
    harness: Harness,
    scan: fn() -> Vec<external_cache_sessions::JsonlSessionMeta>,
    read_detail: fn(&std::path::Path) -> Option<Arc<external_cache_sessions::JsonlSessionDetail>>,
    limit: usize,
    since_timestamp: Option<i64>,
) -> Vec<RawDbCacheEvent> {
    let per_session_limit = limit;
    let global_cap = limit.saturating_mul(10);
    let mut all_rows: Vec<RawDbCacheEvent> = Vec::new();

    for meta in scan() {
        if since_timestamp.is_some_and(|since| {
            external_cache_sessions::source_file_mtime_is_not_newer_than(&meta, since)
        }) {
            continue;
        }
        let Some(detail) = read_detail(&meta.jsonl_path) else {
            continue;
        };
        let mut session_rows: Vec<RawDbCacheEvent> = detail
            .events
            .iter()
            .filter_map(|event| {
                if let Some(since) = since_timestamp {
                    if event.timestamp_ms <= since {
                        return None;
                    }
                }
                Some(RawDbCacheEvent {
                    harness,
                    message_id: event.message_id.clone(),
                    session_id: event.session_id.clone(),
                    timestamp: event.timestamp_ms,
                    input_tokens: event.input_tokens,
                    cache_read: event.cache_read,
                    cache_write: event.cache_write,
                    total_tokens: event.total_tokens,
                    agent: event.model.clone(),
                    finish: event.finish.clone(),
                    native_turn_id: None,
                    context_limit: event.context_limit,
                    provider: harness.jsonl_provider().map(str::to_owned),
                    model: event.model.clone(),
                    broca: None,
                    cache_reported: true,
                })
            })
            .collect();
        session_rows.sort_by_key(|r| std::cmp::Reverse(r.timestamp));
        session_rows.truncate(per_session_limit);
        all_rows.extend(session_rows);
    }

    all_rows.sort_by_key(|r| std::cmp::Reverse(r.timestamp));
    all_rows.truncate(global_cap);
    all_rows
}

/// Minimum prompt shrink (tokens) between consecutive steps to count as a
/// Magic-Context-initiated drop (vs token-accounting noise). MC reclaims are
/// large (tens of thousands+); this stays well above per-step jitter.
const DROP_MARKER_MIN_TOKENS: i64 = 15_000;

/// Resolve each session's model context window (tokens) from the plugin's
/// context.db `session_meta.last_usage_context_limit`. Read-only and
/// best-effort: a missing DB / column just yields an empty map, and the caller
/// auto-scales those sessions to their own max prompt instead.
fn resolve_session_context_limits(
    keys: &HashSet<(Harness, String)>,
) -> HashMap<(Harness, String), i64> {
    if keys.is_empty() {
        return HashMap::new();
    }
    let Some(db_path) = resolve_db_path() else {
        return HashMap::new();
    };
    let Ok(conn) = open_readonly(&db_path) else {
        return HashMap::new();
    };
    resolve_session_context_limits_from_conn(&conn, keys)
}

fn resolve_session_context_limits_from_conn(
    conn: &Connection,
    keys: &HashSet<(Harness, String)>,
) -> HashMap<(Harness, String), i64> {
    let mut out: HashMap<(Harness, String), i64> = HashMap::new();
    if keys.is_empty() {
        return out;
    }
    // Only the wanted sessions, by primary key: session_meta rows are wide
    // (cached prompt blobs sit before this column), so filtering the whole
    // table read every row of a busy store (35 MB) on each events fetch.
    let wanted: Vec<&str> = keys.iter().map(|(_, id)| id.as_str()).collect();
    let Ok(wanted) = serde_json::to_string(&wanted) else {
        return out;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT session_id, harness, COALESCE(last_usage_context_limit, 0)
         FROM session_meta
         WHERE session_id IN (SELECT value FROM json_each(?1))
           AND COALESCE(last_usage_context_limit, 0) > 0",
    ) else {
        return out;
    };
    let rows = stmt.query_map([wanted], |row| {
        let sid: String = row.get(0)?;
        let harness_str: String = row.get(1)?;
        let limit: i64 = row.get(2)?;
        Ok((sid, harness_str, limit))
    });
    // Index by session id: a strict (harness, id) match misses converted
    // OpenCode sessions whose timeline label (`opencode2`) differs from the
    // label the plugin recorded (`opencode`), which is what drops those
    // sessions onto the auto-scale fallback.
    let mut by_session_id: HashMap<String, Vec<(Harness, i64)>> = HashMap::new();
    if let Ok(rows) = rows {
        for r in rows.flatten() {
            let Ok(harness) = r.1.parse::<Harness>() else {
                continue;
            };
            by_session_id.entry(r.0).or_default().push((harness, r.2));
        }
    }
    for (harness, session_id) in keys {
        let Some(candidates) = by_session_id.get(session_id) else {
            continue;
        };
        // An exact harness label wins when two rows ever share the id;
        // otherwise a row from the same session-id family (OpenCode 1/2)
        // applies. Ids from other families have different shapes and are
        // never aliased.
        let limit = candidates
            .iter()
            .find(|(h, _)| h == harness)
            .or_else(|| {
                candidates
                    .iter()
                    .find(|(h, _)| harness.shares_session_ids_with(*h))
            })
            .map(|(_, limit)| *limit);
        if let Some(limit) = limit {
            out.insert((*harness, session_id.clone()), limit);
        }
    }
    out
}

fn load_transform_decision_causes(
    keys: &HashSet<(Harness, String)>,
) -> HashMap<(Harness, String, String), TransformDecisionCause> {
    if keys.is_empty() {
        return HashMap::new();
    }
    let Some(db_path) = resolve_db_path() else {
        return HashMap::new();
    };
    let Ok(conn) = open_readonly(&db_path) else {
        return HashMap::new();
    };
    load_transform_decision_causes_from_conn(&conn, keys)
}

fn load_transform_decision_causes_from_conn(
    conn: &Connection,
    keys: &HashSet<(Harness, String)>,
) -> HashMap<(Harness, String, String), TransformDecisionCause> {
    let mut out: HashMap<(Harness, String, String), TransformDecisionCause> = HashMap::new();
    if keys.is_empty() {
        return out;
    }
    let session_ids: HashSet<String> = keys.iter().map(|(_, sid)| sid.clone()).collect();
    if session_ids.is_empty() {
        return out;
    }
    let placeholders = vec!["?"; session_ids.len()].join(",");
    let sql = format!(
        "SELECT session_id, harness, message_id, decision, materialize_reason, emergency
         FROM transform_decisions
         WHERE session_id IN ({})",
        placeholders
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return out;
    };
    let rows = stmt.query_map(params_from_iter(session_ids.iter()), |row| {
        let session_id: String = row.get(0)?;
        let harness_str: String = row.get(1)?;
        let message_id: String = row.get(2)?;
        let decision: String = row.get(3)?;
        let materialize_reason: Option<String> = row.get(4)?;
        let emergency: i64 = row.get(5)?;
        Ok((
            session_id,
            harness_str,
            message_id,
            TransformDecisionCause {
                decision,
                materialize_reason,
                emergency: emergency != 0,
            },
        ))
    });
    // Index by session id so a converted OpenCode session whose timeline
    // label (`opencode2`) differs from the recorded label (`opencode`) still
    // sees its decisions; see resolve_session_context_limits_from_conn.
    let mut by_session_id: HashMap<String, Vec<(Harness, String, TransformDecisionCause)>> =
        HashMap::new();
    if let Ok(rows) = rows {
        for row in rows.flatten() {
            let Ok(harness) = row.1.parse::<Harness>() else {
                continue;
            };
            by_session_id
                .entry(row.0)
                .or_default()
                .push((harness, row.2, row.3));
        }
    }
    for (req_harness, session_id) in keys {
        let Some(rows) = by_session_id.get(session_id) else {
            continue;
        };
        // Exact-label rows win when the id was recorded under both labels.
        let has_exact = rows.iter().any(|(h, _, _)| h == req_harness);
        for (harness, message_id, cause) in rows {
            let applies = if has_exact {
                harness == req_harness
            } else {
                req_harness.shares_session_ids_with(*harness)
            };
            if applies {
                out.insert(
                    (*req_harness, session_id.clone(), message_id.clone()),
                    cause.clone(),
                );
            }
        }
    }
    out
}

fn load_transform_failure_sessions(
    keys: &HashSet<(Harness, String)>,
) -> HashSet<(Harness, String)> {
    if keys.is_empty() {
        return HashSet::new();
    }
    let Some(db_path) = resolve_db_path() else {
        return HashSet::new();
    };
    let Ok(conn) = open_readonly(&db_path) else {
        return HashSet::new();
    };
    load_transform_failure_sessions_from_conn(&conn, keys)
}

fn load_transform_failure_sessions_from_conn(
    conn: &Connection,
    keys: &HashSet<(Harness, String)>,
) -> HashSet<(Harness, String)> {
    let mut out = HashSet::new();
    if keys.is_empty() {
        return out;
    }
    let session_ids: HashSet<String> = keys.iter().map(|(_, sid)| sid.clone()).collect();
    let placeholders = vec!["?"; session_ids.len()].join(",");
    let sql = format!(
        "SELECT session_id, harness
         FROM session_meta
         WHERE session_id IN ({})
           AND TRIM(COALESCE(last_transform_error, '')) != ''",
        placeholders
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return out;
    };
    let rows = stmt.query_map(params_from_iter(session_ids.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    });
    // Index by session id so a converted OpenCode session whose timeline
    // label (`opencode2`) differs from the recorded label (`opencode`) still
    // sees its failure flag; see resolve_session_context_limits_from_conn.
    let mut by_session_id: HashMap<String, Vec<Harness>> = HashMap::new();
    if let Ok(rows) = rows {
        for row in rows.flatten() {
            let Ok(harness) = row.1.parse::<Harness>() else {
                continue;
            };
            by_session_id.entry(row.0).or_default().push(harness);
        }
    }
    for (req_harness, session_id) in keys {
        let Some(labels) = by_session_id.get(session_id) else {
            continue;
        };
        // An exact harness label wins; otherwise a label from the same
        // session-id family (OpenCode 1/2) applies.
        let applies = labels.iter().any(|h| h == req_harness)
            || labels
                .iter()
                .any(|h| req_harness.shares_session_ids_with(*h));
        if applies {
            out.insert((*req_harness, session_id.clone()));
        }
    }
    out
}

/// The TTL Magic Context recorded for each session (`session_meta.cache_ttl`),
/// as written: `5m`, `1h`, `never`, ...
fn load_session_cache_ttls(
    keys: &HashSet<(Harness, String)>,
) -> HashMap<(Harness, String), String> {
    if keys.is_empty() {
        return HashMap::new();
    }
    let Some(db_path) = resolve_db_path() else {
        return HashMap::new();
    };
    let Ok(conn) = open_readonly(&db_path) else {
        return HashMap::new();
    };
    load_session_cache_ttls_from_conn(&conn, keys)
}

fn load_session_cache_ttls_from_conn(
    conn: &Connection,
    keys: &HashSet<(Harness, String)>,
) -> HashMap<(Harness, String), String> {
    let mut out = HashMap::new();
    let session_ids: HashSet<String> = keys.iter().map(|(_, sid)| sid.clone()).collect();
    if session_ids.is_empty() {
        return out;
    }
    let placeholders = vec!["?"; session_ids.len()].join(",");
    let sql = format!(
        "SELECT session_id, harness, cache_ttl
         FROM session_meta
         WHERE session_id IN ({})",
        placeholders
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return out;
    };
    let rows = stmt.query_map(params_from_iter(session_ids.iter()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    });
    // Index by session id so a converted OpenCode session whose timeline
    // label (`opencode2`) differs from the recorded label (`opencode`) still
    // sees its TTL; see resolve_session_context_limits_from_conn.
    let mut by_session_id: HashMap<String, Vec<(Harness, String)>> = HashMap::new();
    if let Ok(rows) = rows {
        for (session_id, harness, ttl) in rows.flatten() {
            let (Ok(harness), Some(ttl)) = (harness.parse::<Harness>(), ttl) else {
                continue;
            };
            by_session_id
                .entry(session_id)
                .or_default()
                .push((harness, ttl));
        }
    }
    for (req_harness, session_id) in keys {
        let Some(rows) = by_session_id.get(session_id) else {
            continue;
        };
        let ttl = rows
            .iter()
            .find(|(harness, _)| harness == req_harness)
            .or_else(|| {
                rows.iter()
                    .find(|(harness, _)| req_harness.shares_session_ids_with(*harness))
            });
        if let Some((_, ttl)) = ttl {
            out.insert((*req_harness, session_id.clone()), ttl.clone());
        }
    }
    out
}

fn finish_continues_turn(finish: &str) -> bool {
    matches!(finish, "tool-calls" | "toolUse" | "tool_use")
}

fn build_db_cache_events(rows: Vec<RawDbCacheEvent>, enrich_causes: bool) -> Vec<DbCacheEvent> {
    build_db_cache_events_with_overrides(rows, enrich_causes, None, None, None, None)
}

#[cfg(test)]
fn build_db_cache_events_with_decisions(
    rows: Vec<RawDbCacheEvent>,
    enrich_causes: bool,
    transform_decisions_override: Option<
        HashMap<(Harness, String, String), TransformDecisionCause>,
    >,
) -> Vec<DbCacheEvent> {
    build_db_cache_events_with_attribution(
        rows,
        enrich_causes,
        transform_decisions_override,
        None,
        Some(HashMap::new()),
    )
}

#[cfg(test)]
fn build_db_cache_events_with_attribution(
    rows: Vec<RawDbCacheEvent>,
    enrich_causes: bool,
    transform_decisions_override: Option<
        HashMap<(Harness, String, String), TransformDecisionCause>,
    >,
    transform_failure_sessions_override: Option<HashSet<(Harness, String)>>,
    session_cache_ttls_override: Option<HashMap<(Harness, String), String>>,
) -> Vec<DbCacheEvent> {
    build_db_cache_events_with_overrides(
        rows,
        enrich_causes,
        transform_decisions_override,
        transform_failure_sessions_override,
        session_cache_ttls_override,
        None,
    )
}

/// Each `*_override` replaces what would otherwise be read from the stores on
/// disk, so tests can supply it; `None` reads the store.
fn build_db_cache_events_with_overrides(
    rows: Vec<RawDbCacheEvent>,
    enrich_causes: bool,
    transform_decisions_override: Option<
        HashMap<(Harness, String, String), TransformDecisionCause>,
    >,
    transform_failure_sessions_override: Option<HashSet<(Harness, String)>>,
    session_cache_ttls_override: Option<HashMap<(Harness, String), String>>,
    mc_state_sessions_override: Option<HashSet<(Harness, String)>>,
) -> Vec<DbCacheEvent> {
    // Build a map of earliest timestamp per session in our window so we can
    // detect whether an event is truly the session's first message vs just
    // the oldest event in the current 200-event window. Keyed by
    // (harness, session_id) because OC and Pi may share short ID prefixes
    // and must never alias each other in this analysis.
    let mut earliest_ts_in_window: HashMap<(Harness, String), i64> = HashMap::new();
    for row in &rows {
        earliest_ts_in_window
            .entry((row.harness, row.session_id.clone()))
            .and_modify(|ts| {
                if row.timestamp < *ts {
                    *ts = row.timestamp;
                }
            })
            .or_insert(row.timestamp);
    }

    // OC-side: probe each small session key through the
    // (session_id, time_created) index and stop at its first usable assistant
    // event. The previous GROUP BY evaluated JSON for every row in each giant
    // session every time its chart window or incremental overlap was loaded.
    let mut true_first_sessions: HashSet<(Harness, String)> = HashSet::new();
    let oc_session_ids: Vec<String> = earliest_ts_in_window
        .iter()
        .filter(|((h, _), _)| matches!(h, Harness::Opencode | Harness::Opencode2))
        .map(|((_, sid), _)| sid.clone())
        .collect();
    if !oc_session_ids.is_empty() {
        if let Some(opencode_db_path) = resolve_opencode_db_path() {
            if let Ok((conn, resolved)) = open_opencode_sessions(&opencode_db_path) {
                for &generation in &resolved.generations {
                    let first_event_sql = match generation {
                        OpenCodeStoreGeneration::V1 => FIRST_OPENCODE_CACHE_EVENT_SQL,
                        OpenCodeStoreGeneration::V2 => FIRST_OPENCODE2_CACHE_EVENT_SQL,
                    };
                    let harness = match generation {
                        OpenCodeStoreGeneration::V1 => Harness::Opencode,
                        OpenCodeStoreGeneration::V2 => Harness::Opencode2,
                    };
                    if let Ok(mut stmt) = conn.prepare(first_event_sql) {
                        for sid in &oc_session_ids {
                            if !resolved.owns(sid, generation) {
                                continue;
                            }
                            let db_earliest = stmt
                                .query_row(params![&sid], |row| row.get::<_, i64>(0))
                                .optional()
                                .ok()
                                .flatten();
                            let window_earliest =
                                earliest_ts_in_window.get(&(harness, sid.clone()));
                            if db_earliest
                                .zip(window_earliest)
                                .is_some_and(|(db, window)| *window <= db)
                            {
                                true_first_sessions.insert((harness, sid.clone()));
                            }
                        }
                    }
                }
            }
        }
    }

    // Pi and OMP use the same JSONL shape but remain separate cache lanes.
    let mut pi_true_first: HashSet<(Harness, String)> = HashSet::new();
    let pi_sessions_in_window: Vec<(Harness, String)> = earliest_ts_in_window
        .iter()
        .filter(|((h, _), _)| matches!(h, Harness::Pi | Harness::Omp))
        .map(|((harness, sid), _)| (*harness, sid.clone()))
        .collect();
    if !pi_sessions_in_window.is_empty() {
        let pi_meta_by_id: HashMap<(Harness, String), std::path::PathBuf> =
            pi_sessions::scan_pi_session_dir()
                .into_iter()
                .map(|meta| ((Harness::Pi, meta.session_id), meta.jsonl_path))
                .chain(
                    pi_sessions::scan_omp_session_dir()
                        .into_iter()
                        .map(|meta| ((Harness::Omp, meta.session_id), meta.jsonl_path)),
                )
                .collect();
        for (harness, sid) in pi_sessions_in_window {
            let key = (harness, sid.clone());
            let Some(path) = pi_meta_by_id.get(&key) else {
                continue;
            };
            let Some(detail) = pi_sessions::read_pi_session_detail(path) else {
                continue;
            };
            let db_earliest = detail
                .messages
                .iter()
                .filter(|message| {
                    message.role == "assistant"
                        && message.usage.as_ref().is_some_and(|usage| usage.total > 0)
                })
                .map(|message| message.timestamp_ms)
                .min();
            if let (Some(db_earliest), Some(window_earliest)) =
                (db_earliest, earliest_ts_in_window.get(&key))
            {
                if *window_earliest <= db_earliest {
                    pi_true_first.insert(key);
                }
            }
        }
    }
    let mut antigravity_true_first: HashSet<(Harness, String)> = HashSet::new();
    let antigravity_sessions_in_window: Vec<String> = earliest_ts_in_window
        .iter()
        .filter(|((h, _), _)| *h == Harness::Antigravity)
        .map(|((_, sid), _)| sid.clone())
        .collect();
    if !antigravity_sessions_in_window.is_empty() {
        let antigravity_paths: HashMap<String, std::path::PathBuf> =
            antigravity_sessions::scan_antigravity_session_dir()
                .into_iter()
                .map(|meta| (meta.session_id, meta.transcript_path))
                .collect();
        for sid in antigravity_sessions_in_window {
            let Some(path) = antigravity_paths.get(&sid) else {
                continue;
            };
            let Some(detail) = antigravity_sessions::read_antigravity_session_detail(path) else {
                continue;
            };
            let db_earliest = detail
                .cache_events
                .iter()
                .filter(|event| {
                    event.input_tokens > 0 || event.cache_read_tokens > 0 || event.output_tokens > 0
                })
                .map(|event| event.timestamp_ms)
                .min();
            let key = (Harness::Antigravity, sid);
            if let (Some(db_earliest), Some(window_earliest)) =
                (db_earliest, earliest_ts_in_window.get(&key))
            {
                if *window_earliest <= db_earliest {
                    antigravity_true_first.insert(key);
                }
            }
        }
    }
    let mut jsonl_true_first: HashSet<(Harness, String)> = HashSet::new();
    for (harness, first_lookup) in [
        (
            Harness::ClaudeCode,
            external_cache_sessions::claude_code_first_event_timestamp as fn(&str) -> Option<i64>,
        ),
        (
            Harness::Codex,
            external_cache_sessions::codex_first_event_timestamp as fn(&str) -> Option<i64>,
        ),
    ] {
        for ((_, sid), window_earliest) in earliest_ts_in_window
            .iter()
            .filter(|((h, _), _)| *h == harness)
        {
            if let Some(db_earliest) = first_lookup(sid) {
                if *window_earliest <= db_earliest {
                    jsonl_true_first.insert((harness, sid.clone()));
                }
            }
        }
    }

    // Broca knows from its own run index which step opens a session, so that
    // step, when loaded, is the session's true first request.
    let broca_true_first: Vec<(Harness, String)> = rows
        .iter()
        .filter(|row| {
            row.broca
                .is_some_and(|broca| !broca.aggregate && broca.first_in_session)
        })
        .map(|row| (row.harness, row.session_id.clone()))
        .collect();

    let true_first_sessions: HashSet<(Harness, String)> = true_first_sessions
        .into_iter()
        .chain(pi_true_first)
        .chain(antigravity_true_first)
        .chain(jsonl_true_first)
        .chain(broca_true_first)
        .collect();

    // ── Pass 1: build chronological events (severity assigned in pass 2) ──
    // Cache health is classified by COMPARING each step against the PREVIOUS
    // step's accounting, not by a single-row ratio. A single-row ratio
    // (cache_read / total_prompt) conflates new uncached input — a big tool
    // result or a 30k file read — with cache loss: a perfectly healthy step
    // that merely added uncached input would wrongly read as WARNING. The
    // cross-step retention metric in pass 2 is immune to that and works across
    // providers without per-provider casing.
    let mut chronological = Vec::with_capacity(rows.len());
    for row in rows.into_iter().rev() {
        // hit_ratio is overwritten with the cross-step retention in pass 2 for
        // classified rows; for unclassifiable rows it stays this single-row
        // value (best available with no baseline).
        let total_prompt = row.input_tokens + row.cache_read + row.cache_write;
        let hit_ratio = if total_prompt > 0 {
            row.cache_read as f64 / total_prompt as f64
        } else {
            0.0
        };
        chronological.push(DbCacheEvent {
            harness: row.harness,
            message_id: row.message_id,
            session_id: row.session_id,
            timestamp: row.timestamp,
            input_tokens: row.input_tokens,
            cache_read: row.cache_read,
            cache_write: row.cache_write,
            cache_reported: row.cache_reported,
            total_tokens: row.total_tokens,
            hit_ratio,
            severity: String::new(),
            cause: None,
            agent: row.agent,
            finish: row.finish,
            native_turn_id: row.native_turn_id,
            turn_id: String::new(),
            is_turn_start: false,
            context_limit: row.context_limit.unwrap_or(0),
            context_limit_estimated: false, // set with context_limit below
            is_drop: false,                 // computed in pass 2
            context_reduced_by_mc: false,   // set per session in pass 2
            drop_request_size: None,        // computed in pass 2
            request_body_len: row.broca.and_then(|broca| broca.request_body_len),
            aggregate: row.broca.is_some_and(|broca| broca.aggregate),
            cold_start: row.broca.is_some_and(|broca| broca.first_in_session),
            cache_write_reported: row.broca.is_none_or(|broca| broca.cache_write_reported),
            provider: row.provider,
            model: row.model,
        });
    }

    // Inputs may arrive in any order; sort ascending so "previous" really means
    // "earlier in time" before computing turn IDs and cross-step retention.
    chronological.sort_by_key(|e| e.timestamp);

    // A session where NO row reports a positive cache_read doesn't expose cache
    // accounting at all (e.g. ollama-cloud reports cache_read=0 everywhere). We
    // can't judge its cache health, so every row is UNKNOWN, never a false bust.
    let mut session_has_cache: HashMap<(Harness, String), bool> = HashMap::new();
    // Providers with an explicit cache (Anthropic) report cache writes; an
    // implicit-prefix cache (OpenAI, Gemini) never does. The meter rule for a
    // provider-side miss counts uncached input differently for the two.
    let mut session_reports_cache_writes: HashSet<(Harness, String)> = HashSet::new();
    for e in &chronological {
        let entry = session_has_cache
            .entry((e.harness, e.session_id.clone()))
            .or_insert(false);
        if e.cache_read > 0 {
            *entry = true;
        }
        if e.cache_write > 0 {
            session_reports_cache_writes.insert((e.harness, e.session_id.clone()));
        }
    }
    let session_keys: HashSet<(Harness, String)> = chronological
        .iter()
        .map(|e| (e.harness, e.session_id.clone()))
        .collect();
    let transform_decisions = transform_decisions_override.unwrap_or_else(|| {
        if enrich_causes {
            load_transform_decision_causes(&session_keys)
        } else {
            HashMap::new()
        }
    });
    let transform_failure_sessions = transform_failure_sessions_override.unwrap_or_else(|| {
        if enrich_causes {
            load_transform_failure_sessions(&session_keys)
        } else {
            HashSet::new()
        }
    });
    let session_cache_ttls = session_cache_ttls_override.unwrap_or_else(|| {
        if enrich_causes {
            load_session_cache_ttls(&session_keys)
        } else {
            HashMap::new()
        }
    });
    // Read whether or not causes are enriched: the drop label depends on it,
    // and the Claude Code, Codex and Broca timelines never enrich causes.
    let mc_state_sessions =
        mc_state_sessions_override.unwrap_or_else(|| load_mc_state_sessions(&session_keys));

    // ── Pass 2: turn grouping + cross-step retention severity ──
    // Expected next cache_read = prev.cache_read + growth, where growth is the
    // freshly-cacheable content the previous step contributed:
    //   - Anthropic reports it directly as cache_write (cache_creation tokens).
    //   - When cache_write is absent, use only the previous uncached input.
    //     Generated output (including reasoning) is not automatically part of
    //     the next step's cached input: the host may not resend those bytes.
    // retention = current.cache_read / expected (only when prev had a cache):
    //   >= 0.95 stable · 0.80..0.95 warning · < 0.80 bust · ==0 full_bust
    // (Verified empirically: on a stable step retention is 0.97-1.00+ across
    // anthropic/openai/etc.; real busts land < 0.4. Recovery steps grow exactly
    // as predicted, so they classify stable with no separate "warming" state.)
    let mut seen_sessions: HashSet<(Harness, String)> = HashSet::new();
    let mut last_finish_by_session: HashMap<(Harness, String), String> = HashMap::new();
    let mut current_turn_id_by_session: HashMap<(Harness, String), String> = HashMap::new();
    let mut prev_event_idx_by_session: HashMap<(Harness, String), usize> = HashMap::new();

    for i in 0..chronological.len() {
        let session_key = (
            chronological[i].harness,
            chronological[i].session_id.clone(),
        );

        // OpenCode persists the native user→assistant relationship as `parentID`.
        // It is authoritative even when an interrupted tool step is followed by a
        // queued user message. JSONL harnesses lack that key, so they fall back to
        // their provider-specific tool-continuation finish values.
        let native_turn_id = chronological[i]
            .native_turn_id
            .as_deref()
            .filter(|turn_id| !turn_id.is_empty());
        let prev_finish = last_finish_by_session.get(&session_key).cloned();
        let inferred_is_new_turn = prev_finish
            .as_deref()
            .is_none_or(|finish| !finish_continues_turn(finish));
        let turn_id = native_turn_id.map(ToString::to_string).unwrap_or_else(|| {
            if inferred_is_new_turn {
                chronological[i].message_id.clone()
            } else {
                current_turn_id_by_session
                    .get(&session_key)
                    .cloned()
                    .unwrap_or_else(|| chronological[i].message_id.clone())
            }
        });
        let is_new_turn = current_turn_id_by_session.get(&session_key) != Some(&turn_id);
        chronological[i].is_turn_start = is_new_turn;
        chronological[i].turn_id = turn_id.clone();
        current_turn_id_by_session.insert(session_key.clone(), turn_id);

        // Severity.
        let is_first_in_window = seen_sessions.insert(session_key.clone());
        let uses_codex_no_write_model = chronological[i].harness.uses_codex_no_write_cache_model();
        let no_cache_session = !uses_codex_no_write_model
            && !session_has_cache
                .get(&session_key)
                .copied()
                .unwrap_or(false);
        let cur_read = chronological[i].cache_read;
        let cur_session = chronological[i].session_id.clone();
        let decision_key = (
            chronological[i].harness,
            cur_session.clone(),
            chronological[i].message_id.clone(),
        );
        let context_reduced_by_mc = session_context_reduced_by_mc(
            chronological[i].harness,
            &cur_session,
            &mc_state_sessions,
        );
        chronological[i].context_reduced_by_mc = context_reduced_by_mc;
        // A Magic Context decision explains only a session whose context Magic
        // Context manages; in any other session it must not become the cause.
        let decision_row = transform_decisions
            .get(&decision_key)
            .filter(|_| context_reduced_by_mc);
        let has_transform_failure = transform_failure_sessions.contains(&session_key);
        // A missing decision is normal for routine passes that do not invalidate
        // the cache: the plugin persists decisions only when they bust the cache.
        // Order of attribution for a bust:
        //   1. the cause Magic Context recorded for this request's pass (a pass
        //      that changed nothing records none, see
        //      transform_decision_changed_prompt);
        //   2. a transform error Magic Context recorded for the session;
        //   3. a provider-side loss the timing and usage show (idle expiry, or a
        //      miss right after a warm read), see provider_side_cause;
        //   4. otherwise the origin is unknown.
        // So an expired cache on a request Magic Context also folded is still
        // labelled with the fold.
        let cause_from_decision = || transform_decision_cause(decision_row);
        let cause_from_bust = |provider_side: Option<String>| {
            cause_from_decision()
                .or_else(|| {
                    has_transform_failure.then(|| MC_TRANSFORM_FAILED_OPEN_CAUSE.to_string())
                })
                .or(provider_side)
                .or_else(|| Some(UNATTRIBUTED_CACHE_BUST_CAUSE.to_string()))
        };
        let lifetime = cache_lifetime(
            session_cache_ttls.get(&session_key).map(String::as_str),
            chronological[i].provider.as_deref(),
        );
        let explicit_cache_writes = session_reports_cache_writes.contains(&session_key);

        let (severity, cause, retention): (String, Option<String>, Option<f64>) =
            if chronological[i].aggregate {
                // A run aggregate sums a whole agent loop. Its cached share is
                // shown as-is and it is never compared with the previous run:
                // doing so divided one run's cache reads by the previous run's
                // summed prompt, which reported healthy runs as busts.
                ("aggregate".to_string(), None, None)
            } else if !chronological[i].cache_reported || no_cache_session {
                ("unknown".to_string(), None, None)
            } else if uses_codex_no_write_model {
                if is_first_in_window {
                    if true_first_sessions.contains(&session_key) {
                        (
                            "info".to_string(),
                            Some("First message (new session)".to_string()),
                            None,
                        )
                    } else {
                        ("stable".to_string(), None, None)
                    }
                } else {
                    // Codex/OpenAI implicit caching never reports cache writes.
                    // Its input token count includes the cached portion, so health
                    // is the current read share after normalizing input to the
                    // uncached remainder.
                    let prompt = chronological[i].cache_read + chronological[i].input_tokens;
                    if prompt <= 0 {
                        ("unknown".to_string(), None, None)
                    } else if cur_read == 0 {
                        ("full_bust".to_string(), None, Some(0.0))
                    } else {
                        let ret = cur_read as f64 / prompt as f64;
                        if ret >= 0.95 {
                            ("stable".to_string(), None, Some(ret))
                        } else if ret >= 0.80 {
                            ("warning".to_string(), None, Some(ret))
                        } else {
                            ("bust".to_string(), None, Some(ret))
                        }
                    }
                }
            } else if is_first_in_window {
                if true_first_sessions.contains(&session_key) {
                    (
                        "info".to_string(),
                        Some("First message (new session)".to_string()),
                        None,
                    )
                } else {
                    // No previous step in the loaded window → no baseline to compare
                    // against. Default benign rather than risk a false bust on the
                    // single edge row at the top of the window.
                    ("stable".to_string(), None, None)
                }
            } else if let Some(&prev_idx) = prev_event_idx_by_session.get(&session_key) {
                // Snapshot prev values out before mutating chronological[i].
                let (prev_read, prev_write, prev_input) = {
                    let prev = &chronological[prev_idx];
                    (prev.cache_read, prev.cache_write, prev.input_tokens)
                };
                if prev_read == 0 {
                    // No cache was established on the prior step (cold / still
                    // warming up), so a low/zero cache_read now isn't a LOSS.
                    ("stable".to_string(), None, None)
                } else {
                    let growth = if prev_write > 0 {
                        prev_write
                    } else {
                        prev_input
                    };
                    let expected = prev_read + growth; // > 0 since prev_read > 0
                    let provider_side = || {
                        provider_side_cause(
                            &chronological[prev_idx],
                            &chronological[i],
                            lifetime,
                            explicit_cache_writes,
                        )
                    };
                    if cur_read == 0 {
                        (
                            "full_bust".to_string(),
                            if enrich_causes {
                                cause_from_bust(provider_side())
                            } else {
                                None
                            },
                            Some(0.0),
                        )
                    } else {
                        let ret = cur_read as f64 / expected as f64;
                        if ret >= 0.95 {
                            ("stable".to_string(), None, Some(ret))
                        } else if ret >= 0.80 {
                            (
                                "warning".to_string(),
                                if enrich_causes {
                                    transform_decision_cause(decision_row)
                                } else {
                                    None
                                },
                                Some(ret),
                            )
                        } else {
                            (
                                "bust".to_string(),
                                if enrich_causes {
                                    cause_from_bust(provider_side())
                                } else {
                                    None
                                },
                                Some(ret),
                            )
                        }
                    }
                }
            } else {
                ("stable".to_string(), None, None)
            };

        // Drop detection: a meaningful prompt shrink vs the previous step. In a
        // session Magic Context manages that is its reclaim, so (if not already)
        // attach the DB-recorded transform decision to explain WHY it dropped.
        // Elsewhere no decision is consulted; when the source records request
        // sizes, note whether the request itself got smaller.
        let mut is_drop = false;
        let mut drop_request_size = None;
        let mut cause = cause;
        if let Some(&prev_idx) = prev_event_idx_by_session
            .get(&session_key)
            .filter(|_| !chronological[i].aggregate)
        {
            let (prev_prompt, prev_request_len) = {
                let prev = &chronological[prev_idx];
                (
                    prev.input_tokens + prev.cache_read + prev.cache_write,
                    prev.request_body_len,
                )
            };
            let cur_prompt = chronological[i].input_tokens
                + chronological[i].cache_read
                + chronological[i].cache_write;
            if prev_prompt - cur_prompt >= DROP_MARKER_MIN_TOKENS {
                is_drop = true;
                if cause.is_none() && enrich_causes && context_reduced_by_mc {
                    cause = cause_from_decision();
                }
                drop_request_size = prev_request_len.zip(chronological[i].request_body_len).map(
                    |(prev_len, cur_len)| {
                        if cur_len < prev_len {
                            DropRequestSize::Smaller
                        } else {
                            DropRequestSize::NotSmaller
                        }
                    },
                );
            }
        }

        chronological[i].severity = severity;
        chronological[i].cause = cause;
        chronological[i].is_drop = is_drop;
        chronological[i].drop_request_size = drop_request_size;
        if chronological[i].severity == "info" {
            chronological[i].cold_start = true;
        }
        if let Some(ret) = retention {
            // Display the cross-step RETENTION (cache held vs expected), not the
            // single-row prompt-composition ratio, so bars/percentages reflect
            // actual cache health.
            chronological[i].hit_ratio = ret;
        }

        if chronological[i].aggregate {
            // A run total is no baseline for the next request: the step after
            // it has nothing comparable to be measured against.
            prev_event_idx_by_session.remove(&session_key);
        } else if chronological[i].cache_reported {
            prev_event_idx_by_session.insert(session_key.clone(), i);
        }
        last_finish_by_session.insert(
            session_key,
            chronological[i].finish.clone().unwrap_or_default(),
        );
    }

    // ── Context-window scale: attach each session's context limit ──
    // Prefer a per-event JSONL limit (Codex reports the model context window
    // on token_count events), then the plugin's recorded limit, then the
    // session's own max prompt so the timeline still shows the sawtooth shape.
    let recorded_limits = resolve_session_context_limits(&session_keys);
    let mut max_prompt_by_session: HashMap<(Harness, String), i64> = HashMap::new();
    for e in &chronological {
        let prompt = e.input_tokens + e.cache_read + e.cache_write;
        let entry = max_prompt_by_session
            .entry((e.harness, e.session_id.clone()))
            .or_insert(0);
        if prompt > *entry {
            *entry = prompt;
        }
    }
    for e in &mut chronological {
        if e.context_limit > 0 {
            e.context_limit_estimated = false;
            continue;
        }
        let key = (e.harness, e.session_id.clone());
        let recorded = recorded_limits.get(&key).copied().filter(|&l| l > 0);
        match recorded {
            Some(limit) => {
                e.context_limit = limit;
                e.context_limit_estimated = false;
            }
            None => {
                // No recorded limit → max-prompt fallback. Mark it estimated so
                // the frontend collapses it to a stable per-session value (the
                // batch-local max climbs on the incremental fetch path).
                e.context_limit = max_prompt_by_session
                    .get(&key)
                    .copied()
                    .filter(|&m| m > 0)
                    .unwrap_or(0);
                e.context_limit_estimated = e.context_limit > 0;
            }
        }
    }

    chronological
}

pub fn get_cache_events_from_db(limit: usize, since_timestamp: Option<i64>) -> Vec<DbCacheEvent> {
    const MERGED_TIMELINE_LOOKBACK_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
    // This one-shot merged feed has no active dashboard caller. Keep its OpenCode
    // JSON extraction bounded so a future caller cannot accidentally scan years
    // of message history.
    let floor =
        since_timestamp.unwrap_or_else(|| now_millis().saturating_sub(MERGED_TIMELINE_LOOKBACK_MS));
    let mut rows = load_raw_db_cache_events(limit, Some(floor)).unwrap_or_default();
    rows.extend(load_raw_pi_cache_events(limit, Some(floor)));
    rows.extend(load_raw_antigravity_cache_events(limit, Some(floor)));
    let (claude_rows, codex_rows) = load_raw_external_cache_events_parallel(limit, Some(floor));
    rows.extend(claude_rows);
    rows.extend(codex_rows);
    // Newest-first across all harnesses, then truncate to the same global cap
    // the OpenCode-only path used so the merged feed never balloons unbounded.
    rows.sort_by_key(|r| std::cmp::Reverse(r.timestamp));
    rows.truncate(limit.saturating_mul(10));
    build_db_cache_events(rows, true)
}

#[derive(Debug, Clone)]
struct CacheSessionListEntry {
    harness: Harness,
    session_id: String,
    last_activity_ms: i64,
    title: Option<String>,
}

/// Broca's state root: `$BROCA_STATE_ROOT` when set, else the first default
/// location that holds a run index.
fn broca_state_root() -> Option<PathBuf> {
    let root = std::env::var_os("BROCA_STATE_ROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if let Some(root) = root {
        return root.join("run-index.db").is_file().then_some(root);
    }
    let home = dirs::home_dir()?;
    [
        home.join(".local/share/cortexkit/broca"),
        home.join(".local/share/cortexkit/run/broca-state"),
    ]
    .into_iter()
    .find(|root| root.join("run-index.db").is_file())
}

fn open_broca_store(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_millis(50))?;
    // Any sort that remains stays in memory instead of a temporary file.
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(conn)
}

mod broca_run_index;

/// A `BrocaRunIndex` with the store path and file identity it was built from.
type CachedBrocaRunIndex = (PathBuf, Option<(u64, u64)>, broca_run_index::BrocaRunIndex);

/// The process-wide `BrocaRunIndex`.
static BROCA_RUN_INDEX: OnceLock<Mutex<Option<CachedBrocaRunIndex>>> = OnceLock::new();

/// Refreshes the shared run index from `conn` (the store at `path`) and runs
/// `f` on it. A replaced store file starts a fresh index.
fn with_broca_run_index<T>(
    conn: &Connection,
    path: &Path,
    f: impl FnOnce(&mut broca_run_index::BrocaRunIndex) -> T,
) -> Option<T> {
    let file_key = std::fs::metadata(path)
        .ok()
        .as_ref()
        .and_then(broca_wal::file_identity);
    let mut guard = BROCA_RUN_INDEX
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()?;
    if !guard
        .as_ref()
        .is_some_and(|(cached, key, _)| cached == path && *key == file_key)
    {
        *guard = Some((path.to_path_buf(), file_key, Default::default()));
    }
    let (_, _, index) = guard.as_mut()?;
    if index.refresh(conn, std::time::Instant::now()).is_err() {
        // Leave nothing half-read behind for the next poll to build on.
        *guard = None;
        return None;
    }
    Some(f(index))
}

fn load_broca_cache_sessions(limit: usize) -> Vec<CacheSessionListEntry> {
    let Some(root) = broca_state_root() else {
        return Vec::new();
    };
    let path = root.join("run-index.db");
    let Ok(conn) = open_broca_store(&path) else {
        return Vec::new();
    };
    with_broca_run_index(&conn, &path, |index| index.list(limit))
        .map(|listed| broca_list_entries(listed, Some(&root), limit))
        .unwrap_or_default()
}

// Every Broca run is started by one of our own systems (Alfonso heads and
// workers, prefrontal, the historian, the dreamer), so every Broca session is
// managed and none is filtered out by session-name prefix.
//
// Sessions come from `export_facts` (finished runs) and, when the store has
// it, from `run_index` rows still `active`, so a session whose first run is
// in progress is listed before any of its runs has finished. Both tables hold
// the same JSON identity; `json()` normalizes the index's spelling to the one
// `json_extract` returns for the facts, so one session is one row.
//
// A running run's index row is stamped once, when the run starts, and Broca
// does not touch it again until the run ends; the steps in between are only
// appended to the session's WAL. The Cache tab refetches a session's events
// only when its listed activity moves, so a session dated by that stamp alone
// stayed frozen at whatever its WAL held when it was first listed: a short
// run (a gather research run) first seen just after `run_started` showed no steps
// until it finished. With `wal_state_root`, a session with a running run is
// dated by its live WAL's modification time as well, which moves on every
// append. Such sessions are fetched past `limit` (there are only a few), so a
// long run started before newer sessions can still rise into the list.
//
// The grouping itself is `BrocaRunIndex::list`, which production keeps across
// polls; this builds a fresh index from `conn` each call.
#[cfg(test)]
fn load_broca_cache_sessions_from_conn(
    conn: &Connection,
    wal_state_root: Option<&Path>,
    limit: usize,
) -> rusqlite::Result<Vec<CacheSessionListEntry>> {
    let mut index = broca_run_index::BrocaRunIndex::default();
    index.refresh(conn, std::time::Instant::now())?;
    Ok(broca_list_entries(index.list(limit), wal_state_root, limit))
}

fn broca_list_entries(
    listed: Vec<broca_run_index::ListedSession>,
    wal_state_root: Option<&Path>,
    limit: usize,
) -> Vec<CacheSessionListEntry> {
    let mut sessions = Vec::new();
    for listed in listed {
        let (session_id, mut activity, running) =
            (listed.identity, listed.activity, listed.running);
        if running {
            if let Some(written) = wal_state_root
                .zip(broca_wal::SessionIdentity::from_json(&session_id))
                .and_then(|(root, identity)| live_wal_modified_ms(root, &identity))
            {
                activity = activity.max(written);
            }
        }
        let title = serde_json::from_str::<serde_json::Value>(&session_id)
            .ok()
            .and_then(|identity| identity["session"].as_str().map(str::to_owned));
        sessions.push(CacheSessionListEntry {
            harness: Harness::Broca,
            title,
            session_id,
            last_activity_ms: activity,
        });
    }
    sessions.sort_by_key(|row| std::cmp::Reverse(row.last_activity_ms));
    sessions.truncate(limit);
    sessions
}

/// When the session's live WAL was last written, in Unix milliseconds, or
/// `None` when it has no live WAL (not started yet, or already archived).
fn live_wal_modified_ms(state_root: &Path, identity: &broca_wal::SessionIdentity) -> Option<i64> {
    let path = state_root
        .join("wal")
        .join(format!("{}.wal", identity.addr()));
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since_epoch = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since_epoch.as_millis()).ok()
}

fn get_broca_session_cache_events(
    session_id: &str,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<DbCacheEvent> {
    let Some(root) = broca_state_root() else {
        return Vec::new();
    };
    let path = root.join("run-index.db");
    let Ok(conn) = open_broca_store(&path) else {
        return Vec::new();
    };
    // The session's run ids let its totals be read through the run_id index
    // instead of filtering every fact by its JSON session.
    let Some(run_ids) = with_broca_run_index(&conn, &path, |index| index.run_ids(session_id))
    else {
        return Vec::new();
    };
    let snapshot = broca_wal::SessionIdentity::from_json(session_id)
        .and_then(|identity| broca_wal::session_runs(&root, &identity));
    let wal_runs = snapshot.as_ref().map(|(runs, _)| runs.as_slice());
    let partial = snapshot.as_ref().is_some_and(|(_, note)| note.is_some());
    load_broca_cache_events_with_compatibility(
        &conn,
        session_id,
        Some(&run_ids),
        wal_runs,
        !partial,
        limit,
        since_timestamp,
    )
    .map(|rows| build_db_cache_events(rows, false))
    .unwrap_or_default()
}

// A Broca session's timeline combines two sources:
//
// - the session's WAL (`wal_runs`), read live by `broca_wal`: one row per
//   model step (provider request), including the steps of a run that is
//   still going. These rows are classified step against step exactly like
//   OpenCode requests.
// - `run-index.db` `export_facts`: one row per billing segment of a finished
//   run, whose `segment_json.usage` is the SUM of every step in the run's
//   agent loop. A run the WAL does not show steps for (its WAL is missing,
//   unreadable, not yet read that far, or `wal_runs` is `None` altogether)
//   stays one aggregate row, which `build_db_cache_events` never compares
//   with another row.
//
// `limit` and `since_timestamp` select runs, not steps: a run's steps are
// always loaded together so a run is never cut in half.
#[cfg(test)]
fn load_broca_cache_events_from_conn(
    conn: &Connection,
    session_id: &str,
    wal_runs: Option<&[broca_wal::WalRun]>,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> rusqlite::Result<Vec<RawDbCacheEvent>> {
    load_broca_cache_events_with_compatibility(
        conn,
        session_id,
        None,
        wal_runs,
        true,
        limit,
        since_timestamp,
    )
}

fn load_broca_cache_events_with_compatibility(
    conn: &Connection,
    session_id: &str,
    run_ids: Option<&[String]>,
    wal_runs: Option<&[broca_wal::WalRun]>,
    allow_totals: bool,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> rusqlite::Result<Vec<RawDbCacheEvent>> {
    struct RunRows {
        activity: i64,
        rows: Vec<RawDbCacheEvent>,
    }
    // A compatibility stop promises only the verified WAL prefix, not later
    // completed runs from the index that the reader could not interpret.
    let totals = if !allow_totals {
        Vec::new()
    } else {
        load_broca_run_totals(conn, session_id, run_ids)?
    };
    let mut runs: Vec<RunRows> = Vec::with_capacity(totals.len());
    let mut stepped: HashSet<&str> = HashSet::new();
    for run in wal_runs.unwrap_or_default() {
        if run.steps.is_empty() {
            continue;
        }
        let total = totals.iter().find(|total| total.message_id == run.run_id);
        let rows = broca_wal_step_rows(session_id, run, total);
        let last_step = rows.last().map_or(i64::MIN, |row| row.timestamp);
        runs.push(RunRows {
            activity: total.map_or(last_step, |total| total.timestamp.max(last_step)),
            rows,
        });
        stepped.insert(run.run_id.as_str());
    }
    for total in &totals {
        if !stepped.contains(total.message_id.as_str()) {
            runs.push(RunRows {
                activity: total.timestamp,
                rows: vec![total.clone()],
            });
        }
    }
    // Stable, so runs sharing a time keep WAL order, then total order.
    runs.sort_by_key(|run| run.activity);

    // The session's first run opens it; its first row could not have read
    // the cache. Decided before the window below so a window that starts
    // later never relabels its oldest run.
    if let Some(broca) = runs
        .first_mut()
        .and_then(|run| run.rows.first_mut())
        .and_then(|row| row.broca.as_mut())
    {
        broca.first_in_session = true;
    }

    let runs: Vec<RunRows> = match since_timestamp {
        Some(since) => runs
            .into_iter()
            .filter(|run| run.activity >= since)
            .collect(),
        None => {
            let keep = limit.unwrap_or(200).max(1);
            let skip = runs.len().saturating_sub(keep);
            runs.into_iter().skip(skip).collect()
        }
    };
    Ok(runs.into_iter().flat_map(|run| run.rows).collect())
}

// One row per finished Broca run, oldest first, summing the run's facts.
// `provider` and `model` come from the run's last fact, so a run that
// switched models reports the one it ended on.
//
// `usage.cached_input_tokens` (reads) and `usage.cache_write_tokens` (writes)
// are each absent, never 0, when the provider did not report them. The sums
// below coalesce absent to 0 only for arithmetic; `cache_reported` (reads) and
// `write_reported` (writes) record whether any segment carried the key, and
// the view shows "not reported" rather than the 0 when it did not.
//
// With `run_ids` (the session's runs, from `BrocaRunIndex`) the facts are
// found through the `export_facts(run_id)` index; without, by filtering every
// fact's JSON session, which reads the whole table.
fn load_broca_run_totals(
    conn: &Connection,
    session_id: &str,
    run_ids: Option<&[String]>,
) -> rusqlite::Result<Vec<RawDbCacheEvent>> {
    let run_filter = if run_ids.is_some() {
        "run_id IN (SELECT value FROM json_each(?2)) AND"
    } else {
        "?2 IS NULL AND"
    };
    let run_ids = run_ids
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let mut stmt = conn.prepare(&format!(
        "WITH facts AS (
             SELECT run_id, segment_json,
                    ROW_NUMBER() OVER (PARTITION BY run_id ORDER BY export_seq DESC) AS newest
             FROM export_facts
             WHERE {run_filter} json_extract(segment_json, '$.session') = ?1
         )
         SELECT run_id,
                MAX(CAST(json_extract(segment_json, '$.occurred_at_ms') AS INTEGER)) AS activity,
                SUM(COALESCE(CAST(json_extract(segment_json, '$.usage.input_tokens') AS INTEGER), 0)),
                SUM(COALESCE(CAST(json_extract(segment_json, '$.usage.cached_input_tokens') AS INTEGER), 0)),
                SUM(COALESCE(CAST(json_extract(segment_json, '$.usage.cache_write_tokens') AS INTEGER), 0)),
                SUM(COALESCE(CAST(json_extract(segment_json, '$.usage.output_tokens') AS INTEGER), 0)),
                MAX(CASE WHEN newest = 1 THEN json_extract(segment_json, '$.provider') END),
                MAX(CASE WHEN newest = 1 THEN json_extract(segment_json, '$.model') END),
                MAX(json_extract(segment_json, '$.usage.cached_input_tokens') IS NOT NULL),
                MAX(json_extract(segment_json, '$.usage.cache_write_tokens') IS NOT NULL),
                MAX(json_extract(segment_json, '$.terminal_reason'))
         FROM facts
         GROUP BY run_id HAVING activity IS NOT NULL
         ORDER BY activity, run_id"
    ))?;
    let rows = stmt.query_map(params![session_id, run_ids], |row| {
        let run_id: String = row.get(0)?;
        let input: i64 = row.get(2)?;
        let read: i64 = row.get(3)?;
        let write: i64 = row.get(4)?;
        let output: i64 = row.get(5)?;
        let provider: Option<String> = row.get(6)?;
        let model: Option<String> = row.get(7)?;
        Ok(RawDbCacheEvent {
            harness: Harness::Broca,
            message_id: run_id.clone(),
            session_id: session_id.to_owned(),
            timestamp: row.get(1)?,
            input_tokens: input,
            cache_read: read,
            cache_write: write,
            total_tokens: input + read + write + output,
            agent: provider_model_label(provider.as_deref(), model.as_deref()),
            // Only a run's final segment carries its terminal reason
            // (completed, error, cancelled, ...), so an errored run is
            // labelled as such rather than looking like a normal one.
            finish: row.get(10)?,
            native_turn_id: Some(run_id),
            context_limit: None,
            cache_reported: row.get::<_, i64>(8)? != 0,
            provider,
            model,
            broca: Some(BrocaRow {
                aggregate: true,
                cache_write_reported: row.get::<_, i64>(9)? != 0,
                first_in_session: false,
                request_body_len: None,
            }),
        })
    })?;
    rows.collect()
}

/// One row per finished model step of a WAL run, in step order. `total` is
/// the run's `export_facts` total when it has finished, used only to fill in
/// what the WAL left out.
fn broca_wal_step_rows(
    session_id: &str,
    run: &broca_wal::WalRun,
    total: Option<&RawDbCacheEvent>,
) -> Vec<RawDbCacheEvent> {
    // A step the WAL recorded no time for takes the time of the step before
    // it (or, leading the run, the run's first recorded step time, else the
    // run's start, else its end). Times are then kept strictly increasing,
    // nudging a tie by 1 ms, because the timeline orders rows by time alone
    // and must not swap two steps of one run.
    let fallback_ts = run
        .steps
        .iter()
        .find_map(|step| step.ts_ms)
        .or(run.ts_ms)
        .or(total.map(|total| total.timestamp))
        .unwrap_or(0);
    let mut previous_ts: Option<i64> = None;
    let mut rows = Vec::with_capacity(run.steps.len());
    for step in &run.steps {
        let base = step.ts_ms.or(previous_ts).unwrap_or(fallback_ts);
        let timestamp = previous_ts.map_or(base, |previous| base.max(previous + 1));
        previous_ts = Some(timestamp);
        let usage = step.usage;
        let input = usage.input_tokens.unwrap_or(0);
        let read = usage.cached_input_tokens.unwrap_or(0);
        let write = usage.cache_write_tokens.unwrap_or(0);
        let provider = step
            .provider
            .clone()
            .or_else(|| total.and_then(|total| total.provider.clone()));
        let model = step
            .model
            .clone()
            .or_else(|| total.and_then(|total| total.model.clone()));
        rows.push(RawDbCacheEvent {
            harness: Harness::Broca,
            message_id: format!("{}#{}", run.run_id, step.step_id),
            session_id: session_id.to_owned(),
            timestamp,
            input_tokens: input,
            cache_read: read,
            cache_write: write,
            cache_reported: usage.cached_input_tokens.is_some(),
            total_tokens: input + read + write + usage.output_tokens.unwrap_or(0),
            agent: provider_model_label(provider.as_deref(), model.as_deref()),
            finish: step.finish_reason.clone(),
            // Every step of one run answers the same prompt, so the run is the turn.
            native_turn_id: Some(run.run_id.clone()),
            // The window the run was admitted with; Magic Context records no
            // limit for Broca sessions, so without it the timeline scaled each
            // session by its own largest prompt.
            context_limit: run.context_limit,
            provider,
            model,
            broca: Some(BrocaRow {
                aggregate: false,
                first_in_session: false,
                cache_write_reported: usage.cache_write_tokens.is_some(),
                request_body_len: step.request_body_len,
            }),
        });
    }
    rows
}

fn provider_model_label(provider: Option<&str>, model: Option<&str>) -> Option<String> {
    provider
        .zip(model)
        .map(|(provider, model)| format!("{provider}/{model}"))
}

/// How the Cache tab list dates an OpenCode session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenCodeCacheActivity {
    /// The session row's own `time_updated`. Right for OpenCode 1, whose host
    /// bumps it on every message write.
    SessionRow,
    /// The later of `session_v2.time_updated` and the session's newest
    /// message row's `time_updated`. OpenCode 2 sets `session_v2.time_updated`
    /// when a prompt is sent and leaves it there for the whole turn, while the
    /// newest `session_message` row (highest `seq`) is rewritten as each step
    /// streams in. Keying on the session row alone froze the Cache tab until
    /// the next prompt.
    NewestMessage,
}

/// Shown on the Cache tab when an OpenCode 2 store's `session_message` table
/// has no `time_updated` column, so the list falls back to the session row's
/// time and cannot see a turn in progress.
const OPENCODE2_ACTIVITY_FALLBACK_NOTE: &str = "This OpenCode 2 database's session_message table has no time_updated column, so OpenCode 2 sessions refresh here only when a new prompt starts, not while a turn is running.";

fn opencode_cache_activity(
    conn: &Connection,
    generation: OpenCodeStoreGeneration,
) -> OpenCodeCacheActivity {
    if generation == OpenCodeStoreGeneration::V1 {
        return OpenCodeCacheActivity::SessionRow;
    }
    // Every OpenCode 2 release from 2.0.3 on creates the column, but a store
    // this reader does not recognise must still list its sessions rather than
    // fail the prepare, which would empty the tab.
    let has_message_time_updated = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_message') WHERE name = 'time_updated')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false);
    if has_message_time_updated {
        OpenCodeCacheActivity::NewestMessage
    } else {
        OpenCodeCacheActivity::SessionRow
    }
}

fn recent_opencode_cache_sessions_sql(
    generation: OpenCodeStoreGeneration,
    activity: OpenCodeCacheActivity,
) -> String {
    let table = opencode_session_table(generation);
    match activity {
        OpenCodeCacheActivity::SessionRow => format!(
            "SELECT id, time_updated, NULLIF(title, '')
     FROM {table}
     WHERE time_archived IS NULL
     ORDER BY time_updated DESC, id DESC
     LIMIT ?1 OFFSET ?2"
        ),
        // One seek on the (session_id, seq) unique index per unarchived
        // session, never a scan or GROUP BY over every message row: this runs
        // on every one-second Cache tab poll. The session row's own time stays
        // in the MAX so a session with no messages yet still has a time.
        OpenCodeCacheActivity::NewestMessage => format!(
            "SELECT s.id,
            MAX(s.time_updated, COALESCE((
                SELECT m.time_updated FROM session_message m
                WHERE m.session_id = s.id
                ORDER BY m.seq DESC
                LIMIT 1
            ), 0)) AS activity,
            NULLIF(s.title, '')
     FROM {table} s
     WHERE s.time_archived IS NULL
     ORDER BY activity DESC, s.id DESC
     LIMIT ?1 OFFSET ?2"
        ),
    }
}

const RECENT_OPENCODE_SESSION_MESSAGES_SQL: &str = "SELECT data
     FROM message
     WHERE session_id = ?1
     ORDER BY time_created DESC
     LIMIT ?2";

const FIRST_OPENCODE_CACHE_EVENT_SQL: &str = "SELECT time_created
     FROM message
     WHERE session_id = ?1
       AND json_extract(data, '$.role') = 'assistant'
       AND COALESCE(CAST(json_extract(data, '$.tokens.total') AS INTEGER), 0) > 0
     ORDER BY time_created ASC
     LIMIT 1";

const RECENT_OPENCODE2_SESSION_MESSAGES_SQL: &str = "SELECT data
     FROM session_message
     WHERE session_id = ?1
     ORDER BY seq DESC
     LIMIT ?2";

const FIRST_OPENCODE2_CACHE_EVENT_SQL: &str = "SELECT time_created
     FROM session_message
     WHERE session_id = ?1 AND type = 'assistant'
       AND json_extract(data, '$.tokens') IS NOT NULL
     ORDER BY seq ASC
     LIMIT 1";

type OpenCodeCachePresenceCache = HashMap<String, (i64, bool)>;

mod opencode_list_cache;

static OPENCODE_LIST_CACHE: OnceLock<Mutex<Option<opencode_list_cache::OpenCodeListCache>>> =
    OnceLock::new();

/// Runs `f` on the process-wide OpenCode list cache for the current store,
/// (re)opening it when the store path or file changed. `None` when there is
/// no OpenCode store or it cannot be opened.
fn with_opencode_list_cache<T>(
    f: impl FnOnce(&mut opencode_list_cache::OpenCodeListCache) -> T,
) -> Option<T> {
    let path = resolve_opencode_db_path()?;
    let mut guard = OPENCODE_LIST_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()?;
    if !guard.as_ref().is_some_and(|cache| cache.serves(&path)) {
        *guard = None;
        *guard = Some(opencode_list_cache::OpenCodeListCache::open(&path).ok()?);
    }
    guard.as_mut().map(f)
}

/// The recent OpenCode sessions for the Cache tab, plus a note to show when
/// OpenCode 2 sessions can only be dated by their session row (see
/// `OPENCODE2_ACTIVITY_FALLBACK_NOTE`). Served from `OpenCodeListCache`,
/// which reads only what changed since the previous poll.
fn load_recent_opencode_cache_sessions(
    limit: usize,
    hidden_subagent_ids: &HashSet<String>,
) -> (Vec<CacheSessionListEntry>, Option<&'static str>) {
    with_opencode_list_cache(|cache| {
        cache.recent_sessions(limit, hidden_subagent_ids, std::time::Instant::now())
    })
    .unwrap_or((Vec::new(), None))
}

/// The same list from one connection with nothing kept between calls: the
/// reference `OpenCodeListCache` must agree with.
#[cfg(test)]
fn load_recent_opencode_cache_sessions_uncached(
    conn: &Connection,
    limit: usize,
    hidden_subagent_ids: &HashSet<String>,
) -> (Vec<CacheSessionListEntry>, Option<&'static str>) {
    let Ok(resolved) = resolve_opencode_sessions(conn) else {
        return (Vec::new(), None);
    };
    let note = resolved
        .generations
        .iter()
        .find_map(|&generation| opencode_cache_activity_note(conn, generation));
    let mut sessions = Vec::new();
    for &generation in &resolved.generations {
        let rows = load_recent_opencode_cache_sessions_from_conn(
            conn,
            generation,
            limit,
            hidden_subagent_ids,
        );
        sessions.extend(
            rows.into_iter()
                .filter(|row| resolved.owns(&row.session_id, generation)),
        );
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.last_activity_ms));
    sessions.truncate(limit);
    (sessions, note)
}

fn opencode_cache_activity_note(
    conn: &Connection,
    generation: OpenCodeStoreGeneration,
) -> Option<&'static str> {
    (generation == OpenCodeStoreGeneration::V2
        && opencode_cache_activity(conn, generation) == OpenCodeCacheActivity::SessionRow)
        .then_some(OPENCODE2_ACTIVITY_FALLBACK_NOTE)
}

#[cfg(test)]
fn load_recent_opencode_cache_sessions_from_conn(
    conn: &Connection,
    generation: OpenCodeStoreGeneration,
    limit: usize,
    hidden_subagent_ids: &HashSet<String>,
) -> Vec<CacheSessionListEntry> {
    load_recent_opencode_cache_sessions_with_cache(
        conn,
        generation,
        limit,
        hidden_subagent_ids,
        &mut HashMap::new(),
    )
}

fn load_recent_opencode_cache_sessions_with_cache(
    conn: &Connection,
    generation: OpenCodeStoreGeneration,
    limit: usize,
    hidden_subagent_ids: &HashSet<String>,
    presence_cache: &mut OpenCodeCachePresenceCache,
) -> Vec<CacheSessionListEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let activity = opencode_cache_activity(conn, generation);
    let mut candidate_sql = recent_opencode_cache_sessions_sql(generation, activity);
    if generation == OpenCodeStoreGeneration::V1
        && table_exists(conn, "session_v2")
        && table_exists(conn, "session_message")
    {
        candidate_sql = candidate_sql
            .replace(
                "WHERE time_archived IS NULL",
                "WHERE time_archived IS NULL AND id NOT IN (SELECT id FROM session_v2)",
            )
            .replace(
                "WHERE s.time_archived IS NULL",
                "WHERE s.time_archived IS NULL AND s.id NOT IN (SELECT id FROM session_v2)",
            );
    }
    let Ok(mut candidates_stmt) = conn.prepare(&candidate_sql) else {
        return Vec::new();
    };
    let harness = opencode_generation_harness(generation);
    filter_opencode_cache_candidates(
        conn,
        generation,
        limit,
        hidden_subagent_ids,
        presence_cache,
        |page_limit, offset| {
            let rows = candidates_stmt
                .query_map(params![page_limit, offset], |row| {
                    Ok(CacheSessionListEntry {
                        harness,
                        session_id: row.get(0)?,
                        last_activity_ms: row.get(1)?,
                        title: row.get(2)?,
                    })
                })
                .ok()?;
            Some(rows.flatten().collect())
        },
    )
}

fn opencode_generation_harness(generation: OpenCodeStoreGeneration) -> Harness {
    match generation {
        OpenCodeStoreGeneration::V1 => Harness::Opencode,
        OpenCodeStoreGeneration::V2 => Harness::Opencode2,
    }
}

/// Walks candidate sessions newest first, `page(limit, offset)` at a time,
/// and keeps those that are not hidden and hold at least one cache event,
/// until `limit` are found or the scan budget runs out.
fn filter_opencode_cache_candidates(
    conn: &Connection,
    generation: OpenCodeStoreGeneration,
    limit: usize,
    hidden_subagent_ids: &HashSet<String>,
    presence_cache: &mut OpenCodeCachePresenceCache,
    mut page: impl FnMut(i64, i64) -> Option<Vec<CacheSessionListEntry>>,
) -> Vec<CacheSessionListEntry> {
    const ABSOLUTE_MAX_SCANNED_SESSIONS: usize = 2_000;
    if limit == 0 {
        return Vec::new();
    }

    // One extra result budget after the first 4x page gets past a dense recent
    // run of eventless or hidden sessions. The floor gives small requests the
    // same protection without letting metadata polling grow unbounded.
    let max_scanned_sessions = limit
        .saturating_mul(5)
        .clamp(256, ABSOLUTE_MAX_SCANNED_SESSIONS);
    let batch_size = limit.saturating_mul(4).clamp(1, max_scanned_sessions);
    let (recent_messages_sql, first_event_sql) = match generation {
        OpenCodeStoreGeneration::V1 => (
            RECENT_OPENCODE_SESSION_MESSAGES_SQL,
            FIRST_OPENCODE_CACHE_EVENT_SQL,
        ),
        OpenCodeStoreGeneration::V2 => (
            RECENT_OPENCODE2_SESSION_MESSAGES_SQL,
            FIRST_OPENCODE2_CACHE_EVENT_SQL,
        ),
    };
    let Ok(mut recent_messages_stmt) = conn.prepare(recent_messages_sql) else {
        return Vec::new();
    };
    let Ok(mut event_stmt) = conn.prepare(first_event_sql) else {
        return Vec::new();
    };
    let mut sessions = Vec::with_capacity(limit);
    let mut scanned = 0usize;

    while sessions.len() < limit && scanned < max_scanned_sessions {
        let page_limit = batch_size.min(max_scanned_sessions - scanned);
        let Ok(page_limit) = i64::try_from(page_limit) else {
            break;
        };
        let Ok(offset) = i64::try_from(scanned) else {
            break;
        };
        let Some(page) = page(page_limit, offset) else {
            break;
        };
        let page_len = page.len();
        scanned = scanned.saturating_add(page_len);

        for candidate in page {
            if hidden_subagent_ids.contains(&candidate.session_id) {
                continue;
            }
            // A session that once held a cache event is not probed again when
            // its activity moves; only a session without one is. Re-probing
            // every active session read up to 200 of its newest message
            // bodies on every poll. (A revert that deletes every assistant
            // message would leave the session listed with an empty window.)
            let cached_presence = presence_cache
                .get(&candidate.session_id)
                .filter(|(time_updated, has_event)| {
                    *has_event || *time_updated == candidate.last_activity_ms
                })
                .map(|(_, has_event)| *has_event);
            let has_event = cached_presence.unwrap_or_else(|| {
                // Most active sessions have a cache event in their newest rows.
                // Keep that fast path, then use the authoritative indexed probe
                // only when the bounded lookback misses.
                const CACHE_EVENT_LOOKBACK_MESSAGES: i64 = 200;
                let recent_has_event = recent_messages_stmt
                    .query_map(
                        params![&candidate.session_id, CACHE_EVENT_LOOKBACK_MESSAGES],
                        |row| row.get::<_, String>(0),
                    )
                    .ok()
                    .is_some_and(|rows| {
                        rows.flatten().any(|data| {
                            serde_json::from_str::<serde_json::Value>(&data)
                                .ok()
                                .is_some_and(|message| {
                                    message.get("role").and_then(serde_json::Value::as_str)
                                        == Some("assistant")
                                        && message
                                            .pointer("/tokens/total")
                                            .and_then(serde_json::Value::as_i64)
                                            .unwrap_or(0)
                                            > 0
                                })
                        })
                    });
                let has_event = recent_has_event
                    || event_stmt
                        .query_row(params![&candidate.session_id], |_| Ok(()))
                        .optional()
                        .ok()
                        .flatten()
                        .is_some();
                presence_cache.insert(
                    candidate.session_id.clone(),
                    (candidate.last_activity_ms, has_event),
                );
                has_event
            });
            if has_event {
                sessions.push(candidate);
                if sessions.len() == limit {
                    break;
                }
            }
        }
        if page_len < usize::try_from(page_limit).unwrap_or(usize::MAX) {
            break;
        }
    }

    sessions
}

fn resolve_store_db_path() -> Option<PathBuf> {
    let data_dir = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            dirs::home_dir()
                .unwrap_or_default()
                .join(".local")
                .join("share")
        });
    let path = data_dir
        .join("cortexkit")
        .join("magic-context")
        .join("store.db");
    path.exists().then_some(path)
}

/// The Claude Code, Codex and Broca sessions among `keys` that Magic Context
/// holds state for in its store.db. Those hosts have no Magic Context plugin
/// state of their own, so this is how the dashboard knows Magic Context runs
/// in one of their sessions.
fn load_mc_state_sessions(keys: &HashSet<(Harness, String)>) -> HashSet<(Harness, String)> {
    // Most timelines (OpenCode, Pi) have no such session; skip the store then.
    if !keys
        .iter()
        .any(|(harness, _)| harness.mc_state_lives_in_store())
    {
        return HashSet::new();
    }
    let Some(path) = resolve_store_db_path() else {
        return HashSet::new();
    };
    load_mc_state_sessions_from_path(&path, keys)
}

fn load_mc_state_sessions_from_path(
    path: &Path,
    keys: &HashSet<(Harness, String)>,
) -> HashSet<(Harness, String)> {
    let Ok(conn) = open_readonly(&path.to_path_buf()) else {
        return HashSet::new();
    };
    load_mc_state_sessions_from_conn(&conn, keys)
}

fn load_mc_state_sessions_from_conn(
    conn: &Connection,
    keys: &HashSet<(Harness, String)>,
) -> HashSet<(Harness, String)> {
    let external_session_ids: Vec<String> = keys
        .iter()
        .filter(|(harness, _)| harness.mc_state_lives_in_store())
        .map(|(_, session_id)| session_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if external_session_ids.is_empty() || !table_exists(conn, "mc_cache_state") {
        return HashSet::new();
    }

    let values = vec!["(?)"; external_session_ids.len()].join(",");
    let sql = format!(
        "WITH wanted(session_id) AS (VALUES {values})
         SELECT DISTINCT w.session_id
         FROM wanted w
         JOIN mc_cache_state m
           ON m.session_id = w.session_id
           OR (m.session_id >= (w.session_id || char(0x241F))
               AND m.session_id < (w.session_id || char(0x2420)))"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return HashSet::new();
    };
    let rows = stmt.query_map(params_from_iter(external_session_ids.iter()), |row| {
        row.get::<_, String>(0)
    });
    let Ok(rows) = rows else {
        return HashSet::new();
    };
    let managed_ids: HashSet<String> = rows.flatten().collect();
    keys.iter()
        .filter(|(harness, session_id)| {
            harness.mc_state_lives_in_store() && managed_ids.contains(session_id)
        })
        .cloned()
        .collect()
}

/// Whether the Cache list shows this session by default. "Managed" here means
/// one of our own systems runs the session (every Broca run) or Magic Context
/// runs in it; it does not mean Magic Context manages the session's context.
/// See `session_context_reduced_by_mc` for that.
fn is_managed_cache_session(
    harness: Harness,
    session_id: &str,
    detected: &HashSet<(Harness, String)>,
) -> bool {
    harness.has_magic_context_plugin_state()
        || harness == Harness::Broca
        || detected.contains(&(harness, session_id.to_string()))
}

/// Whether Magic Context manages this session's context, so a prompt drop in
/// it is Magic Context's reclaim. True on hosts with Magic Context plugin
/// state, and on Claude Code, Codex and Broca only when store.db holds Magic
/// Context state for the session (`mc_state` from `load_mc_state_sessions`).
/// Unlike `is_managed_cache_session`, a Broca session is not counted by
/// default.
fn session_context_reduced_by_mc(
    harness: Harness,
    session_id: &str,
    mc_state: &HashSet<(Harness, String)>,
) -> bool {
    harness.has_magic_context_plugin_state()
        || (harness.mc_state_lives_in_store()
            && mc_state.contains(&(harness, session_id.to_string())))
}

pub fn load_cache_session_titles(
    keys: &HashSet<(Harness, String)>,
) -> HashMap<(Harness, String), String> {
    let mut titles = HashMap::new();
    let opencode_ids: Vec<String> = keys
        .iter()
        .filter(|(harness, _)| matches!(harness, Harness::Opencode | Harness::Opencode2))
        .map(|(_, sid)| sid.clone())
        .collect();
    if !opencode_ids.is_empty() {
        if let Some(path) = resolve_opencode_db_path() {
            if let Ok((conn, resolved)) = open_opencode_sessions(&path) {
                for &generation in &resolved.generations {
                    let harness = match generation {
                        OpenCodeStoreGeneration::V1 => Harness::Opencode,
                        OpenCodeStoreGeneration::V2 => Harness::Opencode2,
                    };
                    let placeholders = vec!["?"; opencode_ids.len()].join(",");
                    let sql = format!(
                        "SELECT id, COALESCE(title, '') FROM {} WHERE id IN ({placeholders})",
                        opencode_session_table(generation)
                    );
                    if let Ok(mut stmt) = conn.prepare(&sql) {
                        if let Ok(rows) = stmt
                            .query_map(params_from_iter(opencode_ids.iter()), |row| {
                                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                            })
                        {
                            for (sid, title) in rows.flatten() {
                                if !title.is_empty() && resolved.owns(&sid, generation) {
                                    titles.insert((harness, sid), title);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for (harness, sessions) in [
        (Harness::Pi, pi_sessions::scan_pi_session_dir()),
        (Harness::Omp, pi_sessions::scan_omp_session_dir()),
    ] {
        for meta in sessions {
            let key = (harness, meta.session_id.clone());
            if keys.contains(&key) {
                titles.insert(key, clean_pi_title(meta.session_name, &meta.first_message));
            }
        }
    }
    for meta in antigravity_sessions::scan_antigravity_session_dir() {
        let key = (Harness::Antigravity, meta.session_id.clone());
        if keys.contains(&key) {
            titles.insert(key, meta.title);
        }
    }
    for meta in external_cache_sessions::scan_claude_code_session_dir() {
        let key = (Harness::ClaudeCode, meta.session_id.clone());
        if keys.contains(&key) {
            titles.insert(key, basename(&meta.cwd));
        }
    }
    for meta in external_cache_sessions::scan_codex_session_dir() {
        let key = (Harness::Codex, meta.session_id.clone());
        if keys.contains(&key) {
            titles.insert(key, basename(&meta.cwd));
        }
    }

    titles
}

pub fn load_cache_subagent_flags(
    keys: &HashSet<(Harness, String)>,
) -> HashMap<(Harness, String), bool> {
    let mut out = HashMap::new();
    for harness in [
        Harness::Opencode,
        Harness::Opencode2,
        Harness::Pi,
        Harness::Omp,
        Harness::Antigravity,
    ] {
        if keys.iter().any(|(h, _)| *h == harness) {
            for (session_id, is_subagent) in load_subagent_map_for_harness(harness) {
                let key = (harness, session_id);
                if keys.contains(&key) {
                    out.insert(key, is_subagent);
                }
            }
        }
    }
    out
}

pub fn get_session_cache_stats_from_db(
    limit: usize,
    show_unmanaged: bool,
    hide_subagents: bool,
    harness_filter: Option<Harness>,
) -> Vec<SessionCacheStats> {
    // The list endpoint carries only metadata. Cache totals are derived from the
    // same bounded per-session windows that the frontend already loads for the
    // cards and chart, so the 1s reconcile never recomputes global aggregates.
    let mut pre_cap_subagent_flags = HashMap::new();
    if hide_subagents {
        for harness in [
            Harness::Opencode,
            Harness::Opencode2,
            Harness::Pi,
            Harness::Omp,
            Harness::Antigravity,
        ] {
            if harness_filter.is_none_or(|filter| filter == harness) {
                pre_cap_subagent_flags.extend(
                    load_subagent_map_for_harness(harness)
                        .into_iter()
                        .map(|(session_id, is_subagent)| ((harness, session_id), is_subagent)),
                );
            }
        }
        // OpenCode's own parent ids only matter when OpenCode sessions are
        // listed; reading them for another harness filter cost every poll.
        if harness_filter
            .is_none_or(|filter| matches!(filter, Harness::Opencode | Harness::Opencode2))
        {
            mark_opencode_store_children_as_subagents(&mut pre_cap_subagent_flags);
        }
    }
    let hidden_opencode_ids: HashSet<String> = pre_cap_subagent_flags
        .iter()
        .filter(|((harness, _), is_subagent)| {
            matches!(harness, Harness::Opencode | Harness::Opencode2) && **is_subagent
        })
        .map(|((_, session_id), _)| session_id.clone())
        .collect();
    let includes_harness = |harness| harness_filter.is_none_or(|filter| filter == harness);

    let (
        (mut sessions, opencode_activity_note),
        pi_sessions,
        omp_sessions,
        antigravity_sessions_meta,
        claude_sessions,
        codex_sessions,
    ) = std::thread::scope(|scope| {
        let opencode = scope.spawn(|| {
            // One OpenCode database serves both harness filters: the
            // store's generation decides whether its rows are OpenCode or
            // OpenCode 2, so rows of the other generation are dropped here.
            if includes_harness(Harness::Opencode) || includes_harness(Harness::Opencode2) {
                let (mut rows, note) =
                    load_recent_opencode_cache_sessions(limit, &hidden_opencode_ids);
                rows.retain(|row| includes_harness(row.harness));
                (rows, note)
            } else {
                (Vec::new(), None)
            }
        });
        let pi = scope.spawn(|| {
            if includes_harness(Harness::Pi) {
                pi_sessions::scan_pi_cache_session_dir()
            } else {
                Vec::new()
            }
        });
        let omp = scope.spawn(|| {
            if includes_harness(Harness::Omp) {
                pi_sessions::scan_omp_cache_session_dir()
            } else {
                Vec::new()
            }
        });
        let antigravity = scope.spawn(|| {
            if includes_harness(Harness::Antigravity) {
                antigravity_sessions::scan_antigravity_cache_session_dir()
            } else {
                Vec::new()
            }
        });
        let claude = scope.spawn(|| {
            if includes_harness(Harness::ClaudeCode) {
                external_cache_sessions::scan_claude_code_session_dir()
            } else {
                Vec::new()
            }
        });
        let codex = scope.spawn(|| {
            if includes_harness(Harness::Codex) {
                external_cache_sessions::scan_codex_session_dir()
            } else {
                Vec::new()
            }
        });
        (
            opencode.join().unwrap_or_default(),
            pi.join().unwrap_or_default(),
            omp.join().unwrap_or_default(),
            antigravity.join().unwrap_or_default(),
            claude.join().unwrap_or_default(),
            codex.join().unwrap_or_default(),
        )
    });
    if includes_harness(Harness::Broca) {
        sessions.extend(load_broca_cache_sessions(limit));
    }
    sessions.extend(pi_sessions.into_iter().map(|meta| CacheSessionListEntry {
        harness: Harness::Pi,
        session_id: meta.session_id,
        last_activity_ms: meta.modified,
        title: Some(clean_pi_title(meta.session_name, &meta.first_message)),
    }));
    sessions.extend(omp_sessions.into_iter().map(|meta| CacheSessionListEntry {
        harness: Harness::Omp,
        session_id: meta.session_id,
        last_activity_ms: meta.modified,
        title: Some(clean_pi_title(meta.session_name, &meta.first_message)),
    }));
    sessions.extend(
        antigravity_sessions_meta
            .into_iter()
            .map(|meta| CacheSessionListEntry {
                harness: Harness::Antigravity,
                session_id: meta.session_id,
                last_activity_ms: meta.updated_at_ms,
                title: Some(meta.title),
            }),
    );
    sessions.extend(
        claude_sessions
            .into_iter()
            .map(|meta| CacheSessionListEntry {
                harness: Harness::ClaudeCode,
                session_id: meta.session_id,
                last_activity_ms: meta.modified,
                title: Some(basename(&meta.cwd)),
            }),
    );
    sessions.extend(
        codex_sessions
            .into_iter()
            .map(|meta| CacheSessionListEntry {
                harness: Harness::Codex,
                session_id: meta.session_id,
                last_activity_ms: meta.modified,
                title: Some(basename(&meta.cwd)),
            }),
    );

    let candidate_keys: HashSet<(Harness, String)> = sessions
        .iter()
        .map(|row| (row.harness, row.session_id.clone()))
        .collect();
    let detected_managed = load_mc_state_sessions(&candidate_keys);
    if !show_unmanaged {
        sessions.retain(|row| {
            is_managed_cache_session(row.harness, &row.session_id, &detected_managed)
        });
    }
    if hide_subagents {
        sessions.retain(|row| {
            !pre_cap_subagent_flags
                .get(&(row.harness, row.session_id.clone()))
                .copied()
                .unwrap_or(false)
        });
    }
    sessions.sort_by_key(|row| std::cmp::Reverse(row.last_activity_ms));
    sessions.truncate(limit);

    let stat_keys: HashSet<(Harness, String)> = sessions
        .iter()
        .map(|row| (row.harness, row.session_id.clone()))
        .collect();
    let subagent_flags = if hide_subagents {
        pre_cap_subagent_flags
    } else {
        let mut flags = load_cache_subagent_flags(&stat_keys);
        mark_opencode_store_children_as_subagents(&mut flags);
        flags
    };

    sessions
        .into_iter()
        .map(|row| {
            let key = (row.harness, row.session_id.clone());
            let broca_note = if row.harness == Harness::Broca {
                broca_wal::SessionIdentity::from_json(&row.session_id)
                    .and_then(|identity| broca_wal::session_activity_note(&identity))
            } else {
                None
            };
            SessionCacheStats {
                harness: row.harness,
                session_id: row.session_id,
                event_count: 0,
                total_cache_read: 0,
                total_cache_write: 0,
                total_input: 0,
                hit_ratio: 0.0,
                last_timestamp: format_timestamp_iso(row.last_activity_ms),
                last_activity_ms: row.last_activity_ms,
                bust_count: 0,
                managed: is_managed_cache_session(row.harness, &key.1, &detected_managed),
                is_subagent: subagent_flags.get(&key).copied().unwrap_or(false),
                title: row.title,
                activity_note: (row.harness == Harness::Opencode2)
                    .then_some(opencode_activity_note)
                    .flatten()
                    .map(str::to_owned)
                    .or(broca_note),
            }
        })
        .collect()
}

// `limit` caps the returned event count to the most recent N (newest-first
// selection from the DB, then re-sorted to chronological for the chart).
// Passing 0 or a huge value effectively returns the whole session — keep
// the dashboard's PER_SESSION = 200 budget in mind on call sites that go
// straight into a chart, because every event is ~250 bytes of JSON across
// the Tauri IPC boundary and a hot session can produce 30k+ events.
/// `since_timestamp`: when Some, return that session's events with
/// `time_created >= since` in chronological order (used by the dashboard's
/// incremental 1s poll — fetch only what's new). The `>=` (not `>`) is
/// deliberate: it re-includes the caller's last-seen event as a 1-event overlap
/// so `build_db_cache_events` can compute the first NEW event's cross-step
/// severity against a real predecessor; the frontend dedupes the overlap by
/// `message_id`. When None, return the most-recent `limit` events (initial /
/// full-window load).
pub fn get_session_cache_events(
    harness: Harness,
    session_id: &str,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<DbCacheEvent> {
    match harness {
        Harness::Opencode | Harness::Opencode2 => {
            get_opencode_session_cache_events(session_id, limit, since_timestamp)
        }
        Harness::Pi | Harness::Omp => {
            get_pi_session_cache_events(harness, session_id, limit, since_timestamp)
        }
        Harness::Antigravity => {
            get_antigravity_session_cache_events(session_id, limit, since_timestamp)
        }
        Harness::ClaudeCode => {
            get_claude_code_session_cache_events(session_id, limit, since_timestamp)
        }
        Harness::Codex => get_codex_session_cache_events(session_id, limit, since_timestamp),
        Harness::Broca => get_broca_session_cache_events(session_id, limit, since_timestamp),
    }
}

/// Trim a chronologically-ordered event list to at most `target_turns`
/// complete turns, keeping the most recent turns.
fn trim_events_to_turns(events: Vec<DbCacheEvent>, target_turns: usize) -> Vec<DbCacheEvent> {
    if events.is_empty() || target_turns == 0 {
        return Vec::new();
    }
    let turn_starts: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.is_turn_start)
        .map(|(i, _)| i)
        .collect();
    if turn_starts.len() <= target_turns {
        return events;
    }
    let keep_from_idx = turn_starts[turn_starts.len() - target_turns];
    events.into_iter().skip(keep_from_idx).collect()
}

/// Fetch events for one session, trimmed so the result contains at most
/// `target_turns` complete turns (most recent first). Events are returned
/// in chronological order (oldest → newest).
///
/// Strategy: fetch up to `max_events = target_turns * 50` raw events (cap of 50
/// events/turn is conservative — even very heavy tool-use turns rarely exceed
/// that). Then group into turns. If we got more than target_turns, drop oldest
/// events until only `target_turns` most-recent turns remain.
pub fn get_session_cache_events_by_turn_count(
    harness: Harness,
    session_id: &str,
    target_turns: usize,
) -> Vec<DbCacheEvent> {
    let max_events = (target_turns * 50).max(200); // floor to existing limit
    let raw = match harness {
        Harness::Opencode | Harness::Opencode2 => {
            get_opencode_session_cache_events(session_id, Some(max_events), None)
        }
        Harness::Pi | Harness::Omp => {
            get_pi_session_cache_events(harness, session_id, Some(max_events), None)
        }
        Harness::Antigravity => {
            get_antigravity_session_cache_events(session_id, Some(max_events), None)
        }
        Harness::ClaudeCode => {
            get_claude_code_session_cache_events(session_id, Some(max_events), None)
        }
        Harness::Codex => get_codex_session_cache_events(session_id, Some(max_events), None),
        Harness::Broca => get_broca_session_cache_events(session_id, Some(max_events), None),
    };
    trim_events_to_turns(raw, target_turns)
}

fn get_opencode_session_cache_events(
    session_id: &str,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<DbCacheEvent> {
    let Some(opencode_db_path) = resolve_opencode_db_path() else {
        return Vec::new();
    };
    let Ok((conn, sessions)) = open_opencode_sessions(&opencode_db_path) else {
        return Vec::new();
    };
    let Some(generation) = sessions.owner(session_id) else {
        return Vec::new();
    };
    get_opencode_session_cache_events_from_conn(
        &conn,
        generation,
        session_id,
        limit,
        since_timestamp,
    )
}

fn get_opencode_session_cache_events_from_conn(
    conn: &Connection,
    generation: OpenCodeStoreGeneration,
    session_id: &str,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<DbCacheEvent> {
    const V1_COLS: &str = "SELECT CAST(id AS TEXT), session_id, time_created,
                COALESCE(CAST(json_extract(data, '$.tokens.input') AS INTEGER), 0),
                COALESCE(CAST(json_extract(data, '$.tokens.cache.read') AS INTEGER), 0),
                COALESCE(CAST(json_extract(data, '$.tokens.cache.write') AS INTEGER), 0),
                COALESCE(CAST(json_extract(data, '$.tokens.total') AS INTEGER), 0),
                CAST(json_extract(data, '$.agent') AS TEXT),
                 CAST(json_extract(data, '$.finish') AS TEXT),
                 CAST(json_extract(data, '$.parentID') AS TEXT),
                 CAST(COALESCE(json_extract(data, '$.providerID'), json_extract(data, '$.model.providerID')) AS TEXT),
                 CAST(COALESCE(json_extract(data, '$.modelID'), json_extract(data, '$.model.id')) AS TEXT)
         FROM message
         WHERE session_id = ?1
           AND json_extract(data, '$.role') = 'assistant'
           AND COALESCE(CAST(json_extract(data, '$.tokens.total') AS INTEGER), 0) > 0";
    const V2_COLS: &str = "SELECT CAST(id AS TEXT), session_id, time_created,
                COALESCE(CAST(json_extract(data, '$.tokens.input') AS INTEGER), 0),
                COALESCE(CAST(json_extract(data, '$.tokens.cache.read') AS INTEGER), 0),
                COALESCE(CAST(json_extract(data, '$.tokens.cache.write') AS INTEGER), 0),
                COALESCE(CAST(json_extract(data, '$.tokens.input') AS INTEGER), 0)
                  + COALESCE(CAST(json_extract(data, '$.tokens.output') AS INTEGER), 0)
                  + COALESCE(CAST(json_extract(data, '$.tokens.reasoning') AS INTEGER), 0)
                  + COALESCE(CAST(json_extract(data, '$.tokens.cache.read') AS INTEGER), 0)
                  + COALESCE(CAST(json_extract(data, '$.tokens.cache.write') AS INTEGER), 0),
                CAST(json_extract(data, '$.agent') AS TEXT), NULL, NULL,
                CAST(COALESCE(json_extract(data, '$.providerID'), json_extract(data, '$.model.providerID')) AS TEXT),
                CAST(COALESCE(json_extract(data, '$.modelID'), json_extract(data, '$.model.id')) AS TEXT)
         FROM session_message
         WHERE session_id = ?1
           AND type = 'assistant'
           AND json_extract(data, '$.tokens') IS NOT NULL";
    let cols = match generation {
        OpenCodeStoreGeneration::V1 => V1_COLS,
        OpenCodeStoreGeneration::V2 => V2_COLS,
    };
    let harness = match generation {
        OpenCodeStoreGeneration::V1 => Harness::Opencode,
        OpenCodeStoreGeneration::V2 => Harness::Opencode2,
    };

    // Incremental (since): everything at/after the anchor, chronological. No
    // LIMIT — a 1s poll's delta is tiny, and the >= overlap is a single row.
    // Full (no since): the most-recent `limit`, DESC + LIMIT; build_db_cache_events
    // re-sorts ASC to chronological.
    let (sql, params): (String, Vec<Box<dyn rusqlite::types::ToSql>>) = match since_timestamp {
        Some(since) => (
            format!("{cols} AND time_created >= ?2 ORDER BY time_created ASC"),
            vec![
                Box::new(session_id.to_string()) as Box<dyn rusqlite::types::ToSql>,
                Box::new(since),
            ],
        ),
        None => {
            let lim: i64 = match limit {
                Some(n) if n > 0 => n as i64,
                _ => -1, // SQLite: negative LIMIT == no limit.
            };
            (
                format!("{cols} ORDER BY time_created DESC LIMIT ?2"),
                vec![
                    Box::new(session_id.to_string()) as Box<dyn rusqlite::types::ToSql>,
                    Box::new(lim),
                ],
            )
        }
    };

    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let params_refs: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let Ok(rows) = stmt.query_map(params_refs.as_slice(), |row| {
        Ok(RawDbCacheEvent {
            harness,
            message_id: row.get(0)?,
            session_id: row.get(1)?,
            timestamp: row.get(2)?,
            input_tokens: row.get(3)?,
            cache_read: row.get(4)?,
            cache_write: row.get(5)?,
            total_tokens: row.get(6)?,
            agent: row.get(7)?,
            finish: row.get(8)?,
            native_turn_id: row.get(9)?,
            context_limit: None,
            provider: row.get(10)?,
            model: row.get(11)?,
            broca: None,
            cache_reported: true,
        })
    }) else {
        return Vec::new();
    };
    build_db_cache_events(rows.flatten().collect(), true)
}

fn get_pi_session_cache_events(
    harness: Harness,
    session_id: &str,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<DbCacheEvent> {
    let Some(path) = find_pi_session_path_for_harness(harness, session_id) else {
        return Vec::new();
    };
    let Some(detail) = pi_sessions::read_pi_session_detail(&path) else {
        return Vec::new();
    };
    let mut rows: Vec<RawDbCacheEvent> = detail
        .messages
        .iter()
        .filter(|message| message.role == "assistant")
        .filter_map(|message| {
            let usage = message.usage.as_ref()?;
            let (provider, model) = pi_message_provider_model(&message.raw_json);
            (usage.total > 0).then(|| RawDbCacheEvent {
                harness,
                message_id: message.entry_id.clone(),
                session_id: session_id.to_string(),
                timestamp: message.timestamp_ms,
                input_tokens: usage.input as i64,
                cache_read: usage.cache_read as i64,
                cache_write: usage.cache_write as i64,
                total_tokens: usage.total as i64,
                agent: None,
                finish: message.stop_reason.clone(),
                native_turn_id: None,
                context_limit: None,
                provider,
                model,
                broca: None,
                cache_reported: true,
            })
        })
        .collect();
    match since_timestamp {
        // Incremental: keep events at/after the anchor (>= for the 1-event
        // severity overlap), already chronological from the JSONL order.
        Some(since) => rows.retain(|r| r.timestamp >= since),
        // Full: tail-truncate to the most-recent N (JSONL is chronological, so
        // the last N are the freshest).
        None => {
            if let Some(n) = limit {
                if n > 0 && rows.len() > n {
                    let start = rows.len() - n;
                    rows.drain(..start);
                }
            }
        }
    }
    build_db_cache_events(rows, false)
}

fn get_antigravity_session_cache_events(
    session_id: &str,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<DbCacheEvent> {
    let Some(path) = antigravity_sessions::find_antigravity_session_path(session_id) else {
        return Vec::new();
    };
    let Some(detail) = antigravity_sessions::read_antigravity_session_detail(&path) else {
        return Vec::new();
    };
    let mut rows: Vec<RawDbCacheEvent> = detail
        .cache_events
        .iter()
        .filter(|event| {
            event.input_tokens > 0 || event.cache_read_tokens > 0 || event.output_tokens > 0
        })
        .map(|event| RawDbCacheEvent {
            harness: Harness::Antigravity,
            message_id: event.message_id.clone(),
            session_id: session_id.to_string(),
            timestamp: event.timestamp_ms,
            input_tokens: event.input_tokens,
            cache_read: event.cache_read_tokens,
            cache_write: 0,
            cache_reported: true,
            total_tokens: event.total_tokens,
            agent: None,
            finish: event.finish.clone(),
            native_turn_id: None,
            context_limit: None,
            provider: None,
            model: event.model.clone(),
            broca: None,
        })
        .collect();
    match since_timestamp {
        Some(since) => rows.retain(|event| event.timestamp >= since),
        None => {
            if let Some(limit) = limit {
                if limit > 0 && rows.len() > limit {
                    let start = rows.len() - limit;
                    rows.drain(..start);
                }
            }
        }
    }
    build_db_cache_events(rows, false)
}

fn get_claude_code_session_cache_events(
    session_id: &str,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<DbCacheEvent> {
    let Some(meta) = external_cache_sessions::find_claude_code_session_meta(session_id) else {
        return Vec::new();
    };
    get_external_session_cache_events(
        Harness::ClaudeCode,
        session_id,
        &meta,
        external_cache_sessions::read_claude_code_session_detail,
        limit,
        since_timestamp,
    )
}

fn get_codex_session_cache_events(
    session_id: &str,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<DbCacheEvent> {
    let Some(meta) = external_cache_sessions::find_codex_session_meta(session_id) else {
        return Vec::new();
    };
    get_external_session_cache_events(
        Harness::Codex,
        session_id,
        &meta,
        external_cache_sessions::read_codex_session_detail,
        limit,
        since_timestamp,
    )
}

fn get_external_session_cache_events(
    harness: Harness,
    session_id: &str,
    meta: &external_cache_sessions::JsonlSessionMeta,
    read_detail: fn(&Path) -> Option<Arc<external_cache_sessions::JsonlSessionDetail>>,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<DbCacheEvent> {
    if since_timestamp.is_some_and(|since| {
        external_cache_sessions::source_file_mtime_is_not_newer_than(meta, since)
    }) {
        return Vec::new();
    }
    let Some(detail) = read_detail(&meta.jsonl_path) else {
        return Vec::new();
    };
    let mut rows: Vec<RawDbCacheEvent> = detail
        .events
        .iter()
        .map(|event| RawDbCacheEvent {
            harness,
            message_id: event.message_id.clone(),
            session_id: session_id.to_string(),
            timestamp: event.timestamp_ms,
            input_tokens: event.input_tokens,
            cache_read: event.cache_read,
            cache_write: event.cache_write,
            total_tokens: event.total_tokens,
            agent: event.model.clone(),
            finish: event.finish.clone(),
            native_turn_id: None,
            context_limit: event.context_limit,
            provider: harness.jsonl_provider().map(str::to_owned),
            model: event.model.clone(),
            broca: None,
            cache_reported: true,
        })
        .collect();
    match since_timestamp {
        // Incremental: keep events at/after the anchor (>= for the 1-event
        // severity overlap), already chronological from the JSONL order.
        Some(since) => rows.retain(|r| r.timestamp >= since),
        None => {
            if let Some(n) = limit {
                if n > 0 && rows.len() > n {
                    let start = rows.len() - n;
                    rows.drain(..start);
                }
            }
        }
    }
    build_db_cache_events(rows, false)
}

// ── Project resolution ────────────────────────────────────────

#[derive(Debug, Serialize, Clone)]
pub struct ProjectInfo {
    pub identity: String,
    pub label: String,        // friendly name (directory basename or identity)
    pub path: Option<String>, // resolved filesystem path, if found
}

/// Resolve context project identities only against the supplied store and OpenCode path.
/// Config discovery must not scan the operator's other session directories.
pub fn get_projects_for_config(
    conn: &Connection,
    opencode_path: Option<&PathBuf>,
) -> Result<Vec<ProjectInfo>, rusqlite::Error> {
    let mut projects = get_project_identities(conn)?;
    let identities = load_session_identity_map_from_conn(conn);
    let mut paths = HashMap::new();
    let mut names = HashMap::new();
    if let Some(path) = opencode_path {
        if let Ok((opencode, resolved)) = open_opencode_sessions(path) {
            for &generation in &resolved.generations {
                let harness = match generation {
                    OpenCodeStoreGeneration::V1 => Harness::Opencode,
                    OpenCodeStoreGeneration::V2 => Harness::Opencode2,
                };
                if let Ok(mut stmt) = opencode.prepare(&format!(
                    "SELECT id, directory FROM {} WHERE directory IS NOT NULL AND directory != ''",
                    opencode_session_table(generation)
                )) {
                    if let Ok(rows) = stmt.query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    }) {
                        for (session_id, directory) in rows.flatten() {
                            if !resolved.owns(&session_id, generation) {
                                continue;
                            }
                            let identity =
                                lookup_session_identity(&identities, harness, &session_id);
                            if !identity.is_empty() {
                                paths.insert(directory, identity);
                            }
                        }
                    }
                }
            }
            if let Ok(mut stmt) = opencode.prepare("SELECT name, worktree FROM project") {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
                }) {
                    for (name, path) in rows.flatten() {
                        if let Some(name) = name.filter(|name| !name.is_empty()) {
                            names.insert(path.clone(), name);
                        }
                        paths
                            .entry(path.clone())
                            .or_insert_with(|| normalize_stored_project_path(&path));
                    }
                }
            }
        }
    }
    for project in &mut projects {
        if let Some((path, _)) = paths
            .iter()
            .find(|(_, identity)| *identity == &project.identity)
        {
            project.label = names.get(path).cloned().unwrap_or_else(|| basename(path));
            project.path = Some(path.clone());
        }
    }
    Ok(projects)
}

fn get_project_identities(conn: &Connection) -> Result<Vec<ProjectInfo>, rusqlite::Error> {
    let workspace_identities =
        crate::workspaces::extra_workspace_member_identities(conn).unwrap_or_default();

    // UNION only the project-path sources that exist. The dashboard opens the
    // DB read-only and never migrates, so a DB older than the Dreamer V2 schema
    // lacks task_schedule_state / dream_runs; an unconditional UNION would throw
    // "no such table" and break the Projects page instead of degrading.
    let mut sources = vec!["SELECT project_path FROM memories".to_string()];
    if table_exists(conn, "task_schedule_state") {
        sources.push("SELECT project_path FROM task_schedule_state".to_string());
    }
    if table_exists(conn, "dream_runs") {
        sources.push("SELECT project_path FROM dream_runs".to_string());
    }
    let union_sql = format!(
        "{} ORDER BY project_path",
        sources.join("\n         UNION\n         ")
    );
    let mut stmt = conn.prepare(&union_sql)?;
    let stored_values: Vec<String> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut identity_set: HashSet<String> = stored_values
        .into_iter()
        .map(|value| normalize_stored_project_path(&value))
        .filter(|identity| !identity.is_empty())
        .collect();
    identity_set.extend(workspace_identities);
    let mut identities: Vec<String> = identity_set.into_iter().collect();
    identities.sort();

    let projects = identities
        .into_iter()
        .map(|id| ProjectInfo {
            label: id.clone(),
            identity: id,
            path: None,
        })
        .collect();
    Ok(projects)
}

pub fn get_projects(conn: &Connection) -> Result<Vec<ProjectInfo>, rusqlite::Error> {
    // Use the same enumeration as the project list shown to the user.
    let identity_to_row: HashMap<String, ProjectRow> = enumerate_projects_filtered(None)
        .into_iter()
        .map(|row| (row.identity.clone(), row))
        .collect();

    let projects = get_project_identities(conn)?
        .into_iter()
        .map(|project| {
            let id = project.identity;
            let (label, path) = if let Some(row) = identity_to_row.get(&id) {
                (row.display_name.clone(), Some(row.primary_path.clone()))
            } else if id.starts_with("git:") {
                let short = &id[4..std::cmp::min(id.len(), 14)];
                (format!("git:{short}…"), None)
            } else {
                (id.clone(), None)
            };
            ProjectInfo {
                identity: id,
                label,
                path,
            }
        })
        .collect();

    Ok(projects)
}

pub fn enumerate_projects() -> Vec<ProjectRow> {
    enumerate_projects_filtered(None)
}

pub fn enumerate_memory_projects(conn: &Connection) -> Result<Vec<ProjectRow>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT project_path
         FROM memories
         WHERE status = 'active'
         ORDER BY project_path",
    )?;
    let memory_project_values: HashSet<String> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<HashSet<_>, _>>()?;

    // Memory rows usually store a resolved project identity (`git:<hash>` or
    // `dir:<md5-12>`). Some old rows may still store a raw filesystem path.
    // Normalize both shapes so the picker is keyed by identity rather than by
    // whatever path string happened to be written originally.
    let memory_identities: HashSet<String> = memory_project_values
        .iter()
        .map(|value| normalize_stored_project_path(value))
        .collect();

    let mut picker_identities = memory_identities;
    if let Ok(extra) = crate::workspaces::extra_workspace_member_identities(conn) {
        picker_identities.extend(extra);
    }

    let mut all = enumerate_projects_filtered(None);
    let mut known: HashSet<String> = all.iter().map(|r| r.identity.clone()).collect();
    if let Ok(rows) = crate::workspaces::workspace_member_picker_rows(conn) {
        for row in rows {
            if picker_identities.contains(&row.identity) && !known.contains(&row.identity) {
                known.insert(row.identity.clone());
                all.push(row);
            }
        }
    }
    for identity in &picker_identities {
        if !known.contains(identity) {
            let display_name = if identity.starts_with("git:") {
                let short = &identity[4..std::cmp::min(identity.len(), 14)];
                format!("git:{short}…")
            } else if identity.starts_with("dir:") {
                let short = &identity[4..std::cmp::min(identity.len(), 14)];
                format!("dir:{short}…")
            } else {
                basename(identity)
            };
            all.push(ProjectRow {
                identity: identity.clone(),
                display_name,
                primary_path: "".to_string(),
                harnesses: vec![],
                session_count: 0,
            });
        }
    }
    all.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    Ok(all
        .into_iter()
        .filter(|row| picker_identities.contains(&row.identity))
        .collect())
}

/// Return `(identity, directory)` pairs for sessions whose identity was recorded
/// in the session identity map. Missing rows are normal for sessions from before
/// identity tracking was added; those sessions cannot safely contribute a
/// project identity here.
fn mapped_session_directories(
    identities: &SessionIdentityMap,
    include_archived: bool,
) -> Vec<(String, String)> {
    let mut dirs = Vec::new();

    if let Some(oc) = resolve_opencode_db_path() {
        if let Ok((conn, resolved)) = open_opencode_sessions(&oc) {
            let archive_filter = if include_archived {
                ""
            } else {
                " AND time_archived IS NULL"
            };
            for &generation in &resolved.generations {
                let harness = match generation {
                    OpenCodeStoreGeneration::V1 => Harness::Opencode,
                    OpenCodeStoreGeneration::V2 => Harness::Opencode2,
                };
                if let Ok(mut stmt) = conn.prepare(&format!(
                    "SELECT id, COALESCE(directory, '')
                 FROM {}
                  WHERE directory IS NOT NULL AND directory != ''{archive_filter}",
                    opencode_session_table(generation)
                )) {
                    if let Ok(rows) = stmt.query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    }) {
                        for row in rows.flatten() {
                            let (session_id, dir) = row;
                            if !resolved.owns(&session_id, generation) {
                                continue;
                            }
                            let identity =
                                lookup_session_identity(identities, harness, &session_id);
                            if !identity.is_empty() {
                                dirs.push((identity, dir));
                            }
                        }
                    }
                }
            }
        }
    }

    for (harness, sessions) in [
        (Harness::Pi, pi_sessions::scan_pi_session_dir()),
        (Harness::Omp, pi_sessions::scan_omp_session_dir()),
    ] {
        for meta in sessions {
            if meta.cwd.is_empty() {
                continue;
            }
            let identity = lookup_session_identity(identities, harness, &meta.session_id);
            if !identity.is_empty() {
                dirs.push((identity, meta.cwd));
            }
        }
    }
    for meta in antigravity_sessions::scan_antigravity_session_dir() {
        if meta.cwd.is_empty() {
            continue;
        }
        let identity = lookup_session_identity(identities, Harness::Antigravity, &meta.session_id);
        if !identity.is_empty() {
            dirs.push((identity, meta.cwd));
        }
    }

    dirs
}

fn session_identity_by_directory(identities: &SessionIdentityMap) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (identity, dir) in mapped_session_directories(identities, true) {
        map.entry(dir).or_insert(identity);
    }
    map
}

/// Map project identity to a representative real directory using only the session
/// identities recorded in the session identity map. Sessions without a recorded
/// identity are omitted because there is no authoritative project identity to
/// group them under.
fn session_directories_by_identity(include_archived: bool) -> HashMap<String, String> {
    let identities = load_session_identity_map();
    let mut map: HashMap<String, String> = HashMap::new();
    for (identity, dir) in mapped_session_directories(&identities, include_archived) {
        map.entry(identity)
            .and_modify(|existing| {
                if dir_is_better_representative(&dir, existing) {
                    *existing = dir.clone();
                }
            })
            .or_insert(dir);
    }
    map
}

/// True if `candidate` is a better representative directory for a project than
/// `current`. A git WORKTREE shares its main repo's root-commit identity, so
/// several directories can map to one `git:` identity — but the MAIN checkout
/// is the one a user recognizes (and names the project after). A main checkout
/// has `.git` as a directory; a worktree has `.git` as a FILE pointing into the
/// main repo's `.git/worktrees/`. Prefer a main checkout over a worktree; within
/// the same kind, prefer the shorter path (closest to the repo root). Without
/// this, a recent Alfonso/mason worktree (`bg_<hash>`) would win the label and
/// the project would show as `bg_<hash>` instead of e.g. `aft`.
fn dir_is_better_representative(candidate: &str, current: &str) -> bool {
    let cand_main = path_is_main_checkout(candidate);
    let cur_main = path_is_main_checkout(current);
    match (cand_main, cur_main) {
        (true, false) => true,
        (false, true) => false,
        _ => candidate.len() < current.len(),
    }
}

/// A main checkout has `.git` as a directory; a worktree has `.git` as a file.
fn path_is_main_checkout(dir: &str) -> bool {
    std::path::Path::new(dir).join(".git").is_dir()
}

fn enumerate_projects_filtered(project_paths_filter: Option<&HashSet<String>>) -> Vec<ProjectRow> {
    #[derive(Default)]
    struct ProjectAccum {
        opencode_name: Option<String>,
        opencode_path: Option<String>,
        pi_path: Option<String>,
        harnesses: HashSet<Harness>,
        session_count: u32,
    }

    let mut groups: HashMap<String, ProjectAccum> = HashMap::new();
    let session_identities = load_session_identity_map();
    let identity_by_dir = session_identity_by_directory(&session_identities);

    if let Some(opencode_db_path) = resolve_opencode_db_path() {
        if let Ok((conn, resolved)) = open_opencode_sessions(&opencode_db_path) {
            for &generation in &resolved.generations {
                let harness = match generation {
                    OpenCodeStoreGeneration::V1 => Harness::Opencode,
                    OpenCodeStoreGeneration::V2 => Harness::Opencode2,
                };
                if let Ok(mut stmt) = conn.prepare(&format!(
                    "SELECT p.name, p.worktree, COUNT(s.id)
                 FROM project p LEFT JOIN {} s ON s.project_id = p.id
                 GROUP BY p.id, p.name, p.worktree",
                    if generation == OpenCodeStoreGeneration::V1
                        && resolved.generations.contains(&OpenCodeStoreGeneration::V2)
                    {
                        "(SELECT * FROM session WHERE id NOT IN (SELECT id FROM session_v2))"
                    } else {
                        opencode_session_table(generation)
                    }
                )) {
                    if let Ok(rows) = stmt.query_map([], |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    }) {
                        for (name, worktree, count) in rows.flatten() {
                            if let Some(allowed_paths) = project_paths_filter {
                                if !allowed_paths.contains(&worktree) {
                                    continue;
                                }
                            }
                            let Some(identity) = identity_by_dir.get(&worktree).cloned() else {
                                continue;
                            };
                            let entry = groups.entry(identity).or_default();
                            if !name.is_empty() {
                                entry.opencode_name = Some(name);
                            }
                            entry.opencode_path = Some(worktree);
                            if count > 0 {
                                entry.harnesses.insert(harness);
                            }
                            entry.session_count =
                                entry.session_count.saturating_add(count.max(0) as u32);
                        }
                    }
                }
            }
        }
    }

    let mut pi_counts: HashMap<(Harness, String), (String, u32)> = HashMap::new();
    for (harness, sessions) in [
        (Harness::Pi, pi_sessions::scan_pi_session_dir()),
        (Harness::Omp, pi_sessions::scan_omp_session_dir()),
    ] {
        for meta in sessions {
            if let Some(allowed_paths) = project_paths_filter {
                if !allowed_paths.contains(&meta.cwd) {
                    continue;
                }
            }
            let identity = lookup_session_identity(&session_identities, harness, &meta.session_id);
            if identity.is_empty() {
                continue;
            }
            let entry = pi_counts
                .entry((harness, identity))
                .or_insert((meta.cwd, 0));
            entry.1 = entry.1.saturating_add(1);
        }
    }
    for meta in antigravity_sessions::scan_antigravity_session_dir() {
        if let Some(allowed_paths) = project_paths_filter {
            if !allowed_paths.contains(&meta.cwd) {
                continue;
            }
        }
        let identity =
            lookup_session_identity(&session_identities, Harness::Antigravity, &meta.session_id);
        if identity.is_empty() {
            continue;
        }
        let entry = pi_counts
            .entry((Harness::Antigravity, identity))
            .or_insert((meta.cwd, 0));
        entry.1 = entry.1.saturating_add(1);
    }
    if let Some(allowed_paths) = project_paths_filter {
        for project_path in allowed_paths {
            let Some(identity) = identity_by_dir.get(project_path).cloned() else {
                continue;
            };
            groups.entry(identity).or_insert_with(|| ProjectAccum {
                opencode_path: Some(project_path.clone()),
                ..ProjectAccum::default()
            });
        }
    }

    for ((harness, identity), (cwd, count)) in pi_counts {
        let entry = groups.entry(identity).or_default();
        if !cwd.is_empty() || entry.pi_path.is_none() {
            entry.pi_path = Some(cwd);
        }
        entry.harnesses.insert(harness);
        entry.session_count = entry.session_count.saturating_add(count);
    }

    let mut rows: Vec<ProjectRow> = groups
        .into_iter()
        .map(|(identity, group)| {
            let primary_path = group
                .opencode_path
                .clone()
                .or(group.pi_path.clone())
                .unwrap_or_default();
            let display_name = group
                .opencode_name
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| basename(&primary_path));
            let mut harnesses: Vec<Harness> = group.harnesses.into_iter().collect();
            harnesses.sort();
            ProjectRow {
                identity,
                display_name,
                primary_path,
                harnesses,
                session_count: group.session_count,
            }
        })
        .collect();
    rows.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    rows
}

/// Build the Projects card grid. One pass over the session truth
/// (`list_all_sessions`, all harnesses) grouped by project identity, enriched
/// per group with its active-memory count and workspace name. Primary sessions
/// only count toward `session_count`/`last_activity_ms` (subagents are an
/// implementation detail, not a project the user navigates), but a project that
/// has ONLY subagent sessions still appears (so nothing silently vanishes).
///
/// `conn` is the context.db handle (memories + workspaces). Returns cards sorted
/// by last activity, newest first.
pub fn get_project_cards(conn: &Connection) -> Vec<ProjectCard> {
    #[derive(Default)]
    struct Accum {
        display_name: String,
        harnesses: HashSet<Harness>,
        primary_sessions: u32,
        last_activity_ms: i64,
    }

    let mut groups: HashMap<String, Accum> = HashMap::new();
    for row in list_all_sessions(SessionFilter::default()) {
        if row.project_identity.is_empty() {
            continue;
        }
        let entry = groups.entry(row.project_identity.clone()).or_default();
        entry.harnesses.insert(row.harness);
        // First time we see a usable display name / path for this identity, keep
        // it (rows are newest-first, so the freshest label wins).
        if entry.display_name.is_empty()
            && !row.project_display.is_empty()
            && row.project_display != "/"
        {
            entry.display_name = row.project_display.clone();
        }
        if !row.is_subagent {
            entry.primary_sessions = entry.primary_sessions.saturating_add(1);
            if row.last_activity_ms > entry.last_activity_ms {
                entry.last_activity_ms = row.last_activity_ms;
            }
        } else if entry.last_activity_ms == 0 && row.last_activity_ms > 0 {
            // Subagent-only project: still surface a last-activity so it sorts.
            entry.last_activity_ms = row.last_activity_ms;
        }
    }

    // Workspace membership: project identity → workspace name (members ≤ 1 ws).
    let workspace_by_identity = workspace_name_by_identity(conn);
    // Archived sessions can't name a live project's card or hide it by making
    // the directory-existence check use a checkout that no longer exists.
    let dir_by_identity = session_directories_by_identity(false);
    // Resolved once: the home probe canonicalizes the home directory, and asking
    // it per card would repeat that filesystem call for every project.
    let home_project = crate::workspaces::HomeProject::resolve();

    let mut cards: Vec<ProjectCard> = groups
        .into_iter()
        .map(|(identity, accum)| {
            let memory_count = count_memories_matching_identity(conn, &identity).unwrap_or(0);
            let primary_path = dir_by_identity.get(&identity).cloned().unwrap_or_default();
            // Prefer the representative directory's basename for the label: it's
            // resolved to the MAIN checkout (not a worktree), so a project shows as
            // e.g. `aft` rather than a recent worktree's `bg_<hash>` session label.
            // Fall back to the session-derived label, then a short identity.
            let display_name = if !primary_path.is_empty() {
                basename(&primary_path)
            } else if !accum.display_name.is_empty() {
                accum.display_name
            } else {
                short_identity_label(&identity)
            };
            let mut harnesses: Vec<Harness> = accum.harnesses.into_iter().collect();
            harnesses.sort();
            let is_home_project = home_project
                .as_ref()
                .is_some_and(|home| home.matches(&identity, &primary_path));
            ProjectCard {
                workspace_name: workspace_by_identity.get(&identity).cloned(),
                is_home_project,
                identity,
                display_name,
                primary_path,
                harnesses,
                session_count: accum.primary_sessions,
                memory_count,
                last_activity_ms: accum.last_activity_ms,
            }
        })
        // Drop ephemeral noise. Two cases:
        //   1. Deleted worktrees with no surviving primary session and no memory
        //      (orphan subagent rows under a `dir:<hash>` fallback identity).
        //   2. Deleted mason/background worktrees (`bg_<hash>`) that DID own a
        //      primary session: a LIVE worktree coalesces into its git root, so a
        //      card that still resolves to `dir:<hash>` with its own basename means
        //      the worktree was removed and its directory no longer exists on disk.
        // Keep anything with memories (real curated knowledge, even if the dir
        // moved); for memory-less cards, require the representative directory to
        // still exist. An empty path can't be verified, so keep it conservatively.
        .filter(|card| {
            if card.memory_count > 0 {
                return true;
            }
            if card.session_count == 0 {
                return false;
            }
            if card.primary_path.is_empty() {
                return true;
            }
            std::path::Path::new(&card.primary_path).exists()
        })
        .collect();
    cards.sort_by_key(|card| std::cmp::Reverse(card.last_activity_ms));
    cards
}

/// A short, human-ish label for an identity that has no resolved directory name
/// (e.g. a `git:<hash>` whose worktree is gone). Mirrors `enumerate_memory_projects`.
fn short_identity_label(identity: &str) -> String {
    if let Some(rest) = identity.strip_prefix("git:") {
        format!("git:{}…", &rest[..std::cmp::min(rest.len(), 10)])
    } else if let Some(rest) = identity.strip_prefix("dir:") {
        format!("dir:{}…", &rest[..std::cmp::min(rest.len(), 10)])
    } else {
        basename(identity)
    }
}

/// Map each project identity that is a workspace member to its workspace name.
/// Empty (no allocation beyond the map) when the workspace schema isn't present.
fn workspace_name_by_identity(conn: &Connection) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(workspaces) = crate::workspaces::list_workspaces(conn) else {
        return map;
    };
    for ws in workspaces {
        for member in ws.members {
            map.insert(member.project_path, ws.name.clone());
        }
    }
    map
}

// ── Query implementations ─────────────────────────────────────

/// Presence flag for list queries: at least one row in `memory_embeddings` for this
/// memory. Uses EXISTS instead of LEFT JOIN so a memory with multiple model-specific
/// embedding rows still appears once in the result set.
const HAS_EMBEDDING_SELECT: &str =
    "(EXISTS (SELECT 1 FROM memory_embeddings me WHERE me.memory_id = m.id)) AS has_embedding";

/// Resolve a project filter value (an identity like `git:<hash>` / `dir:<sha>`,
/// or a legacy raw filesystem path) into the set of `memories.project_path`
/// values that should be matched against.
///
/// When a project identity is stored directly, which is the common case, it
/// matches exactly. Older rows that still contain raw filesystem paths are
/// normalized with the deterministic directory fallback; this keeps historical
/// non-git rows queryable without probing the filesystem or spawning external
/// tools.
///
/// If nothing normalizes to the filter, treat the filter as an old raw path and
/// query that literal value so external callers keep the pre-identity behavior.
pub(crate) fn resolve_paths_for_memory_filter(
    conn: &Connection,
    project_filter: &str,
) -> Result<Vec<String>, rusqlite::Error> {
    resolve_paths_for_table_filter(conn, "memories", project_filter)
}

/// Count the ACTIVE (active + permanent) memories whose stored `project_path`
/// normalizes to `member_identity`. Archived/superseded rows are excluded — the
/// project card and workspace member count both want the live, injectable pool
/// (matching the Memories tab's "N active" headline), not the full historical
/// table (which is dominated by archived rows after curation).
pub fn count_memories_matching_identity(
    conn: &Connection,
    member_identity: &str,
) -> Result<i64, rusqlite::Error> {
    let paths = resolve_paths_for_memory_filter(conn, member_identity)?;
    if paths.is_empty() {
        return Ok(0);
    }
    let placeholders = build_in_placeholders(paths.len(), 1);
    let sql = format!(
        "SELECT COUNT(*) FROM memories
         WHERE status IN ('active', 'permanent') AND project_path IN ({})",
        placeholders
    );
    conn.query_row(&sql, rusqlite::params_from_iter(paths.iter()), |r| r.get(0))
}

pub(crate) fn bump_project_memory_epoch_for_identity_pub(
    tx: &Transaction<'_>,
    identity: &str,
) -> Result<(), rusqlite::Error> {
    bump_project_memory_epoch_for_identity(tx, identity)
}

/// Resolve a project-identity filter (`git:<sha>` / `dir:<hash>`) to the stored
/// `project_path` values in `table` that normalize to the same identity. Falls
/// back to the raw filter when nothing matches, preserving legacy raw-path callers.
fn resolve_paths_for_table_filter(
    conn: &Connection,
    table: &str,
    project_filter: &str,
) -> Result<Vec<String>, rusqlite::Error> {
    // `table` is a fixed internal literal (never user input), so interpolating
    // it into the DISTINCT query is safe. The set is small (one row per project
    // that ever wrote to the table), bounded by project count, not row count.
    let mut stmt = conn.prepare(&format!("SELECT DISTINCT project_path FROM {table}"))?;
    // Read as Option<String>: some tables (smart_notes, project_key_files) can
    // hold legacy rows with a NULL project_path. A non-Option get() throws
    // "Invalid column type Null" and crashes the whole session-detail view. A
    // NULL path can never normalize to a resolved identity, so we drop them.
    let all_paths: Vec<String> = stmt
        .query_map([], |row| row.get::<_, Option<String>>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();

    let normalized_filter = normalize_stored_project_path(project_filter);
    let mut matched: Vec<String> = all_paths
        .into_iter()
        .filter(|path| normalize_stored_project_path(path) == normalized_filter)
        .collect();

    if matched.is_empty() {
        // No stored path resolves to this identity. Treat the incoming value as
        // a legacy raw path filter for backward compatibility.
        matched.push(project_filter.to_string());
    }
    Ok(matched)
}

/// Build a SQL `IN (?, ?, ...)` placeholder string starting at parameter
/// index `start_idx` (1-based). Returns the placeholder string. Caller is
/// responsible for pushing the actual values onto the params vec in the same
/// order.
fn build_in_placeholders(count: usize, start_idx: usize) -> String {
    (0..count)
        .map(|i| format!("?{}", start_idx + i))
        .collect::<Vec<_>>()
        .join(", ")
}

fn enrich_memories_workspace_source(
    conn: &Connection,
    workspace_id: Option<i64>,
    memories: &mut [Memory],
) -> Result<(), rusqlite::Error> {
    let Some(ws_id) = workspace_id else {
        return Ok(());
    };
    if !crate::workspaces::workspace_schema_ready(conn)? {
        return Ok(());
    }
    for mem in memories.iter_mut() {
        mem.source_display_name = crate::workspaces::display_name_for_memory_in_workspace(
            conn,
            ws_id,
            &mem.project_path,
        )?;
    }
    Ok(())
}

/// A `LIKE ... ESCAPE '\'` pattern that matches `raw` literally anywhere in the
/// value. The escape character itself must be escaped first: an unescaped `\`
/// would swallow the next character, so a Windows path like `C:\Users` would
/// only match `C:Users`.
fn like_contains_pattern(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len() + 2);
    escaped.push('%');
    for ch in raw.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped.push('%');
    escaped
}

/// Parse a search box value that is exactly a memory ID: digits, optionally
/// prefixed with `#` (the form agents use when citing a memory, e.g. `#831`),
/// with surrounding whitespace ignored. Anything else, including an ID that
/// does not fit in an i64, returns None and is searched as ordinary text.
fn parse_memory_id_query(search_query: Option<&str>) -> Option<i64> {
    let trimmed = search_query?.trim();
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Restricts a memory list query to one memory ID, or excludes one.
#[derive(Clone, Copy)]
enum MemoryIdCondition {
    Only(i64),
    Exclude(i64),
}

/// List memories for the Memories view.
///
/// When the search text is exactly a memory ID (`1234` or `#1234`) and that
/// memory passes the project/workspace/status/category filters, the result is
/// that memory followed by the normal text-search results with it removed.
/// `limit`/`offset` page through that combined list, so the exact match only
/// appears on the first page. An ID that does not exist or is filtered out
/// leaves the ordinary text search unchanged.
#[allow(clippy::too_many_arguments)]
pub fn get_memories(
    conn: &Connection,
    project_filter: Option<&str>,
    workspace_filter: Option<i64>,
    status_filter: Option<&str>,
    category_filter: Option<&str>,
    search_query: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Memory>, rusqlite::Error> {
    get_memories_filtered(
        conn,
        project_filter,
        workspace_filter,
        status_filter,
        category_filter,
        search_query,
        false,
        limit,
        offset,
    )
}

/// Same list as [`get_memories`]. `exclude_archived` drops archived rows when
/// no exact status is set, which is the Memories tab default: category totals
/// omit archived rows, and the page must be able to reach every counted row.
#[allow(clippy::too_many_arguments)]
pub fn get_memories_filtered(
    conn: &Connection,
    project_filter: Option<&str>,
    workspace_filter: Option<i64>,
    status_filter: Option<&str>,
    category_filter: Option<&str>,
    search_query: Option<&str>,
    exclude_archived: bool,
    limit: i64,
    offset: i64,
) -> Result<Vec<Memory>, rusqlite::Error> {
    let run =
        |search: Option<&str>, id_condition: Option<MemoryIdCondition>, limit: i64, offset: i64| {
            query_memories(
                conn,
                project_filter,
                workspace_filter,
                status_filter,
                category_filter,
                search,
                id_condition,
                exclude_archived,
                limit,
                offset,
            )
        };

    // A zero limit asks for no rows; skip the ID lookup so it cannot add one.
    if let Some(id) = parse_memory_id_query(search_query).filter(|_| limit != 0) {
        // The exact lookup runs without the search text but with every view
        // filter, so an ID outside the current filters is not surfaced.
        let exact = run(None, Some(MemoryIdCondition::Only(id)), 1, 0)?
            .into_iter()
            .next();
        if let Some(exact) = exact {
            // The combined list is [exact match, text results without it...].
            // The first page holds the exact match plus one fewer text row;
            // later pages read the text results shifted back by one. A negative
            // limit means "no limit" to SQLite and is passed through as-is.
            let text_condition = Some(MemoryIdCondition::Exclude(id));
            if offset > 0 {
                return run(search_query, text_condition, limit, offset - 1);
            }
            let text_limit = if limit > 0 { limit - 1 } else { limit };
            let mut rows = vec![exact];
            if text_limit != 0 {
                rows.extend(run(search_query, text_condition, text_limit, 0)?);
            }
            return Ok(rows);
        }
    }

    run(search_query, None, limit, offset)
}

/// The filtered FTS/LIKE/unfiltered memory list behind `get_memories`, with an
/// optional condition that keeps or drops a single memory ID.
#[allow(clippy::too_many_arguments)]
fn query_memories(
    conn: &Connection,
    project_filter: Option<&str>,
    workspace_filter: Option<i64>,
    status_filter: Option<&str>,
    category_filter: Option<&str>,
    search_query: Option<&str>,
    id_condition: Option<MemoryIdCondition>,
    exclude_archived: bool,
    limit: i64,
    offset: i64,
) -> Result<Vec<Memory>, rusqlite::Error> {
    // The dashboard opens the DB read-only and never migrates it (the plugin owns
    // the schema lifecycle). A new dashboard against a pre-v44 plugin DB lacks the
    // classify columns — select literal defaults instead so the viewer degrades
    // rather than erroring. Mapper indices 21/22/23 stay stable either way.
    let classify_cols = if memories_has_classify_columns(conn) {
        "m.importance, m.scope, m.shareable,"
    } else {
        "50 AS importance, 'project' AS scope, 0 AS shareable,"
    };

    // Degrade gracefully on a pre-vN / never-initialized DB that has no
    // `memory_embeddings` table: the EXISTS subquery would error the whole query
    // (the dashboard opens DBs read-only and never creates tables). Mirror the
    // classify-column degradation and report no embeddings instead of crashing.
    let has_embedding_select = if table_exists(conn, "memory_embeddings") {
        HAS_EMBEDDING_SELECT
    } else {
        "0 AS has_embedding"
    };

    let raw_search = search_query.unwrap_or("").trim().to_string();
    let has_search = !raw_search.is_empty();

    // Sanitize search query for FTS5: wrap each token in double quotes so
    // special characters (/, -, etc.) are treated as literals, matching the
    // plugin's sanitizeFtsQuery() approach.
    let sanitized_fts = if has_search {
        let tokens: Vec<String> = raw_search
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect();
        if tokens.is_empty() {
            String::new()
        } else {
            tokens.join(" ")
        }
    } else {
        String::new()
    };
    let use_fts = !sanitized_fts.is_empty();
    // For very short queries (< 3 chars) or if FTS sanitization produces nothing,
    // fall back to LIKE which handles partial matches better
    let use_like_fallback = has_search && (!use_fts || raw_search.len() < 3);
    let like_pattern = like_contains_pattern(&raw_search);

    // Build WHERE clauses and params dynamically
    let mut conditions = Vec::new();
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if use_fts && !use_like_fallback {
        params.push(Box::new(sanitized_fts.clone()));
        // FTS match uses the first param
    } else if has_search {
        params.push(Box::new(like_pattern.clone()));
        // LIKE uses the first param
    }

    // Workspace filter takes precedence over single-project filter (union of members).
    let resolved_paths: Vec<String> = if let Some(ws_id) = workspace_filter {
        crate::workspaces::resolve_workspace_filter_paths(conn, ws_id)?
    } else if let Some(p) = project_filter {
        resolve_paths_for_memory_filter(conn, p)?
    } else {
        Vec::new()
    };
    if !resolved_paths.is_empty() {
        let start_idx = params.len() + 1;
        for path in &resolved_paths {
            params.push(Box::new(path.clone()));
        }
        let placeholders = build_in_placeholders(resolved_paths.len(), start_idx);
        conditions.push(format!("m.project_path IN ({})", placeholders));
    } else if workspace_filter.is_some() || project_filter.is_some() {
        // A filter WAS requested but resolved to zero paths (e.g. a workspace
        // with no members). Force an empty result — falling through to "no
        // filter" would surface ALL memories under that filter, risking a
        // bulk archive/delete against the wrong rows.
        conditions.push("0 = 1".to_string());
    }
    if let Some(s) = status_filter {
        params.push(Box::new(s.to_string()));
        conditions.push(format!("m.status = ?{}", params.len()));
    } else if exclude_archived {
        // No extra parameter: the clause is a literal, so the LIKE fallback
        // reuses `where_extra` without rebinding it.
        conditions.push("m.status != 'archived'".to_string());
    }
    if let Some(c) = category_filter {
        params.push(Box::new(c.to_string()));
        conditions.push(format!("m.category = ?{}", params.len()));
    }
    // Position in `params` of an excluded ID. The FTS fallback check below
    // binds NULL there instead: `m.id IS NOT NULL` keeps every row, so that
    // check sees the same matches as the search without the exclusion.
    let mut exclude_param_pos = None;
    match id_condition {
        Some(MemoryIdCondition::Only(id)) => {
            params.push(Box::new(id));
            conditions.push(format!("m.id = ?{}", params.len()));
        }
        Some(MemoryIdCondition::Exclude(id)) => {
            exclude_param_pos = Some(params.len());
            params.push(Box::new(id));
            conditions.push(format!("m.id IS NOT ?{}", params.len()));
        }
        None => {}
    }

    let where_extra = if conditions.is_empty() {
        String::new()
    } else {
        format!("AND {}", conditions.join(" AND "))
    };

    // Add limit and offset
    let limit_idx = params.len() + 1;
    let offset_idx = params.len() + 2;
    params.push(Box::new(limit));
    params.push(Box::new(offset));

    let sql = if use_fts && !use_like_fallback {
        // FTS5 search with sanitized query
        format!(
            "SELECT m.id, m.project_path, m.category, m.content, m.normalized_hash,
                    m.source_session_id, m.source_type, m.seen_count, m.retrieval_count,
                    m.first_seen_at, m.created_at, m.updated_at, m.last_seen_at,
                    m.last_retrieved_at, m.status, m.expires_at, m.verification_status,
                    m.verified_at, m.superseded_by_memory_id, m.merged_from, m.metadata_json,
                    {classify_cols}
                    {has_embedding}
             FROM memories m
             INNER JOIN memories_fts ON memories_fts.rowid = m.id
             WHERE memories_fts MATCH ?1
             {}
             ORDER BY rank
             LIMIT ?{} OFFSET ?{}",
            where_extra,
            limit_idx,
            offset_idx,
            has_embedding = has_embedding_select,
        )
    } else if has_search {
        // LIKE fallback for short queries or special-character-heavy input
        format!(
            "SELECT m.id, m.project_path, m.category, m.content, m.normalized_hash,
                    m.source_session_id, m.source_type, m.seen_count, m.retrieval_count,
                    m.first_seen_at, m.created_at, m.updated_at, m.last_seen_at,
                    m.last_retrieved_at, m.status, m.expires_at, m.verification_status,
                    m.verified_at, m.superseded_by_memory_id, m.merged_from, m.metadata_json,
                    {classify_cols}
                    {has_embedding}
             FROM memories m
             WHERE (m.content LIKE ?1 ESCAPE '\\' OR m.category LIKE ?1 ESCAPE '\\')
             {}
             ORDER BY m.updated_at DESC
              LIMIT ?{} OFFSET ?{}",
            where_extra,
            limit_idx,
            offset_idx,
            has_embedding = has_embedding_select,
        )
    } else {
        format!(
            "SELECT m.id, m.project_path, m.category, m.content, m.normalized_hash,
                    m.source_session_id, m.source_type, m.seen_count, m.retrieval_count,
                    m.first_seen_at, m.created_at, m.updated_at, m.last_seen_at,
                    m.last_retrieved_at, m.status, m.expires_at, m.verification_status,
                    m.verified_at, m.superseded_by_memory_id, m.merged_from, m.metadata_json,
                    {classify_cols}
                    {has_embedding}
             FROM memories m
             WHERE 1=1
             {}
             ORDER BY m.updated_at DESC
              LIMIT ?{} OFFSET ?{}",
            where_extra,
            limit_idx,
            offset_idx,
            has_embedding = has_embedding_select,
        )
    };

    // Try FTS first; if it fails (e.g. malformed query despite sanitization), fall back to LIKE
    let result = {
        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(param_refs.as_slice(), map_memory_row)?;
        rows.collect::<Result<Vec<_>, _>>()
    };

    match result {
        Ok(mut memories) if !memories.is_empty() || !use_fts => {
            enrich_memories_workspace_source(conn, workspace_filter, &mut memories)?;
            Ok(memories)
        }
        Ok(empty)
            if use_fts
                && !use_like_fallback
                && (offset > 0 || exclude_param_pos.is_some())
                && {
                    // An empty page past the first one only falls back to LIKE when FTS
                    // matches nothing at all. Otherwise it is just the end of the FTS
                    // results, and a LIKE page at the same offset would splice a
                    // different result set onto the pages already shown. The same holds
                    // for a first page that is empty only because the excluded ID was
                    // the sole FTS match: the caller already shows that memory, and the
                    // search without the exclusion would have stayed on FTS.
                    let mut probe: Vec<&dyn rusqlite::types::ToSql> = params[..params.len() - 2]
                        .iter()
                        .map(|p| p.as_ref())
                        .collect();
                    if let Some(pos) = exclude_param_pos {
                        probe[pos] = &rusqlite::types::Null;
                    }
                    probe.push(&1i64);
                    probe.push(&0i64);
                    conn.prepare(&sql)?
                        .query(probe.as_slice())?
                        .next()?
                        .is_some()
                } =>
        {
            Ok(empty)
        }
        Ok(_empty) if use_fts && !use_like_fallback => {
            // FTS returned nothing — retry with LIKE for better partial matching
            let like_sql = format!(
                "SELECT m.id, m.project_path, m.category, m.content, m.normalized_hash,
                        m.source_session_id, m.source_type, m.seen_count, m.retrieval_count,
                        m.first_seen_at, m.created_at, m.updated_at, m.last_seen_at,
                        m.last_retrieved_at, m.status, m.expires_at, m.verification_status,
                        m.verified_at, m.superseded_by_memory_id, m.merged_from, m.metadata_json,
                        {classify_cols}
                        {has_embedding}
                 FROM memories m
                 WHERE (m.content LIKE ?1 ESCAPE '\\' OR m.category LIKE ?1 ESCAPE '\\')
                 {}
                 ORDER BY m.updated_at DESC
                 LIMIT ?{} OFFSET ?{}",
                where_extra,
                limit_idx,
                offset_idx,
                has_embedding = has_embedding_select,
            );
            // Rebuild params with LIKE pattern instead of FTS query.
            // Project filter uses the same resolved_paths set computed at the
            // top of this function — the path-set is identity-stable for the
            // duration of this call.
            let mut like_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            like_params.push(Box::new(like_pattern));
            // Re-add filter params (matches the order used to build where_extra above)
            for path in &resolved_paths {
                like_params.push(Box::new(path.clone()));
            }
            if let Some(s) = status_filter {
                like_params.push(Box::new(s.to_string()));
            }
            if let Some(c) = category_filter {
                like_params.push(Box::new(c.to_string()));
            }
            if let Some(MemoryIdCondition::Only(id) | MemoryIdCondition::Exclude(id)) = id_condition
            {
                like_params.push(Box::new(id));
            }
            like_params.push(Box::new(limit));
            like_params.push(Box::new(offset));

            let mut stmt = conn.prepare(&like_sql)?;
            let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                like_params.iter().map(|p| p.as_ref()).collect();
            let rows = stmt.query_map(param_refs.as_slice(), map_memory_row)?;
            let mut memories: Vec<Memory> = rows.collect::<Result<Vec<_>, _>>()?;
            enrich_memories_workspace_source(conn, workspace_filter, &mut memories)?;
            Ok(memories)
        }
        Err(e) if use_fts => {
            // FTS query failed — fall back to LIKE
            eprintln!("FTS search failed, falling back to LIKE: {}", e);
            let like_sql = format!(
                "SELECT m.id, m.project_path, m.category, m.content, m.normalized_hash,
                        m.source_session_id, m.source_type, m.seen_count, m.retrieval_count,
                        m.first_seen_at, m.created_at, m.updated_at, m.last_seen_at,
                        m.last_retrieved_at, m.status, m.expires_at, m.verification_status,
                        m.verified_at, m.superseded_by_memory_id, m.merged_from, m.metadata_json,
                        {classify_cols}
                        {has_embedding}
                 FROM memories m
                 WHERE (m.content LIKE ?1 ESCAPE '\\' OR m.category LIKE ?1 ESCAPE '\\')
                 {}
                 ORDER BY m.updated_at DESC
                 LIMIT ?{} OFFSET ?{}",
                where_extra,
                limit_idx,
                offset_idx,
                has_embedding = has_embedding_select,
            );
            let mut like_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            like_params.push(Box::new(like_pattern));
            for path in &resolved_paths {
                like_params.push(Box::new(path.clone()));
            }
            if let Some(s) = status_filter {
                like_params.push(Box::new(s.to_string()));
            }
            if let Some(c) = category_filter {
                like_params.push(Box::new(c.to_string()));
            }
            if let Some(MemoryIdCondition::Only(id) | MemoryIdCondition::Exclude(id)) = id_condition
            {
                like_params.push(Box::new(id));
            }
            like_params.push(Box::new(limit));
            like_params.push(Box::new(offset));

            let mut stmt = conn.prepare(&like_sql)?;
            let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                like_params.iter().map(|p| p.as_ref()).collect();
            let rows = stmt.query_map(param_refs.as_slice(), map_memory_row)?;
            let mut memories: Vec<Memory> = rows.collect::<Result<Vec<_>, _>>()?;
            enrich_memories_workspace_source(conn, workspace_filter, &mut memories)?;
            Ok(memories)
        }
        other => other,
    }
}

pub fn get_primers(
    conn: &Connection,
    project: Option<&str>,
) -> Result<Vec<Primer>, rusqlite::Error> {
    let has_primers: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'primers'",
        [],
        |row| row.get(0),
    )?;
    if has_primers == 0 {
        return Ok(Vec::new());
    }
    let sql = if project.is_some() {
        "SELECT id, project_path, question, answer, status, total_support, last_observed_at, answer_refreshed_at, source_candidate_ids, created_at, updated_at
         FROM primers
         WHERE project_path = ?1
         ORDER BY status ASC, COALESCE(last_observed_at, created_at) DESC, id ASC"
    } else {
        "SELECT id, project_path, question, answer, status, total_support, last_observed_at, answer_refreshed_at, source_candidate_ids, created_at, updated_at
         FROM primers
         ORDER BY project_path ASC, status ASC, COALESCE(last_observed_at, created_at) DESC, id ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| -> Result<Primer, rusqlite::Error> {
        Ok(Primer {
            id: row.get(0)?,
            project_path: row.get(1)?,
            question: row.get(2)?,
            answer: row.get(3)?,
            status: row.get(4)?,
            total_support: row.get(5)?,
            last_observed_at: row.get(6)?,
            answer_refreshed_at: row.get(7)?,
            source_candidate_ids: row.get(8)?,
            created_at: row.get(9)?,
            updated_at: row.get(10)?,
        })
    };
    if let Some(project) = project {
        stmt.query_map(params![project], map_row)?.collect()
    } else {
        stmt.query_map([], map_row)?.collect()
    }
}

/// Read-only view of pending primer candidates (questions the historian emitted
/// that have not yet recurred enough to promote). Newest first. Degrades to an
/// empty list on pre-vN databases that lack the table.
pub fn get_primer_candidates(
    conn: &Connection,
    project: Option<&str>,
) -> Result<Vec<PrimerCandidate>, rusqlite::Error> {
    if !table_exists(conn, "primer_candidates") {
        return Ok(Vec::new());
    }
    let sql = if project.is_some() {
        "SELECT id, project_path, question, session_id, source_compartment_start, source_compartment_end, source_message_time, created_at
         FROM primer_candidates
         WHERE project_path = ?1
         ORDER BY source_message_time DESC, id DESC"
    } else {
        "SELECT id, project_path, question, session_id, source_compartment_start, source_compartment_end, source_message_time, created_at
         FROM primer_candidates
         ORDER BY project_path ASC, source_message_time DESC, id DESC"
    };
    let mut stmt = conn.prepare(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| -> Result<PrimerCandidate, rusqlite::Error> {
        Ok(PrimerCandidate {
            id: row.get(0)?,
            project_path: row.get(1)?,
            question: row.get(2)?,
            session_id: row.get(3)?,
            source_compartment_start: row.get(4)?,
            source_compartment_end: row.get(5)?,
            source_message_time: row.get(6)?,
            created_at: row.get(7)?,
        })
    };
    if let Some(project) = project {
        stmt.query_map(params![project], map_row)?.collect()
    } else {
        stmt.query_map([], map_row)?.collect()
    }
}

/// Read the latest project-scoped memory mural without requiring the dashboard
/// to migrate the plugin database. Older databases simply have no mural row.
pub fn get_mural(
    conn: &Connection,
    project: Option<&str>,
) -> Result<Option<MuralManifest>, rusqlite::Error> {
    let Some(project) = project else {
        return Ok(None);
    };
    if !table_exists(conn, "mural_manifest") {
        return Ok(None);
    }

    // The mural has a fixed size, so use 1,521 as its fallback vision-token
    // estimate. Older databases may not have a token_estimate column; if a newer
    // database does, use its value instead.
    let token_estimate = if table_has_column(conn, "mural_manifest", "token_estimate") {
        "COALESCE(token_estimate, 1521)"
    } else {
        "1521"
    };
    let sql = format!(
        "SELECT project_path, image, rendered_at, {token_estimate} AS token_estimate, width, height
         FROM mural_manifest
         WHERE project_path = ?1"
    );
    conn.query_row(&sql, params![project], |row| {
        Ok(MuralManifest {
            project_path: row.get(0)?,
            image: row.get(1)?,
            rendered_at: row.get(2)?,
            token_estimate: row.get(3)?,
            width: row.get(4)?,
            height: row.get(5)?,
        })
    })
    .optional()
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> bool {
    conn.query_row(
        &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"),
        [column],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

fn table_has_columns(conn: &Connection, table: &str, columns: &[&str]) -> bool {
    columns
        .iter()
        .all(|column| table_has_column(conn, table, column))
}

/// True when the `memories` table carries the v44 classify columns. The
/// dashboard never migrates, so a new dashboard can face a pre-v44 plugin DB.
fn memories_has_classify_columns(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name IN ('importance','scope','shareable')",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n == 3)
    .unwrap_or(false)
}

fn map_memory_row(row: &rusqlite::Row<'_>) -> Result<Memory, rusqlite::Error> {
    Ok(Memory {
        id: row.get(0)?,
        project_path: row.get(1)?,
        category: row.get(2)?,
        content: row.get(3)?,
        normalized_hash: row.get(4)?,
        source_session_id: row.get(5)?,
        source_type: row.get(6)?,
        seen_count: row.get(7)?,
        retrieval_count: row.get(8)?,
        first_seen_at: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        last_seen_at: row.get(12)?,
        last_retrieved_at: row.get(13)?,
        status: row.get(14)?,
        expires_at: row.get(15)?,
        verification_status: row.get(16)?,
        verified_at: row.get(17)?,
        superseded_by_memory_id: row.get(18)?,
        merged_from: row.get(19)?,
        metadata_json: row.get(20)?,
        importance: row.get::<_, Option<i64>>(21)?.unwrap_or(50),
        scope: row
            .get::<_, Option<String>>(22)?
            .unwrap_or_else(|| "project".to_string()),
        shareable: row.get::<_, Option<i64>>(23)?.unwrap_or(0) != 0,
        has_embedding: row.get::<_, i64>(24)? != 0,
        source_display_name: None,
    })
}

pub fn get_memory_stats(
    conn: &Connection,
    project_filter: Option<&str>,
    workspace_filter: Option<i64>,
) -> Result<MemoryStats, rusqlite::Error> {
    get_memory_stats_scoped(
        conn,
        MemoryStatsScope {
            project: project_filter,
            workspace_id: workspace_filter,
            status: None,
            search: None,
            include_archived: false,
        },
    )
}

pub fn get_memory_stats_scoped(
    conn: &Connection,
    scope: MemoryStatsScope<'_>,
) -> Result<MemoryStats, rusqlite::Error> {
    let project_filter = scope.project;
    let workspace_filter = scope.workspace_id;
    let resolved_paths: Vec<String> = if let Some(ws_id) = workspace_filter {
        crate::workspaces::resolve_workspace_filter_paths(conn, ws_id)?
    } else if let Some(p) = project_filter {
        resolve_paths_for_memory_filter(conn, p)?
    } else {
        Vec::new()
    };

    // A filter requested but resolved to zero paths (e.g. an empty workspace)
    // must report ZERO stats, not global totals — otherwise the UI shows every
    // memory's counts under an empty workspace.
    let filter_requested = workspace_filter.is_some() || project_filter.is_some();

    // Build a `project_path IN (?, ?, ...)` fragment and the param refs that
    // back it. Both are empty when no project filter is active.
    let (path_in_clause, path_params): (String, Vec<&dyn rusqlite::types::ToSql>) =
        if resolved_paths.is_empty() {
            if filter_requested {
                ("0 = 1".to_string(), Vec::new())
            } else {
                (String::new(), Vec::new())
            }
        } else {
            let placeholders = build_in_placeholders(resolved_paths.len(), 1);
            (
                format!("project_path IN ({})", placeholders),
                resolved_paths
                    .iter()
                    .map(|p| p as &dyn rusqlite::types::ToSql)
                    .collect(),
            )
        };

    // Helper: assemble the full WHERE clause for a query that may already
    // have other conditions. Returns `WHERE <conds>` or empty.
    let where_with_extra = |existing: &str, has_filter: bool| -> String {
        match (existing.is_empty(), has_filter) {
            (true, true) => format!("WHERE {}", path_in_clause),
            (false, true) => format!("WHERE {} AND {}", existing, path_in_clause),
            (true, false) => String::new(),
            (false, false) => format!("WHERE {}", existing),
        }
    };

    // `path_in_clause` is non-empty both for a real IN-list AND for the forced
    // `0 = 1` empty-filter case, so key the WHERE assembly off it (not off
    // resolved_paths) to honor the zero-stats contract above.
    let has_filter = !path_in_clause.is_empty();

    let total: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM memories {}",
            where_with_extra("", has_filter)
        ),
        path_params.as_slice(),
        |r| r.get(0),
    )?;
    let active: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM memories {}",
            where_with_extra("status = 'active'", has_filter)
        ),
        path_params.as_slice(),
        |r| r.get(0),
    )?;
    let permanent: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM memories {}",
            where_with_extra("status = 'permanent'", has_filter)
        ),
        path_params.as_slice(),
        |r| r.get(0),
    )?;
    let archived: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM memories {}",
            where_with_extra("status = 'archived'", has_filter)
        ),
        path_params.as_slice(),
        |r| r.get(0),
    )?;

    // Count distinct memories that have at least one embedding row. Multiple rows per
    // memory (one per model_id) must not inflate this stat. Guard against a
    // pre-vN/never-initialized DB with no memory_embeddings table (read-only
    // dashboard never creates it) — report 0 rather than crashing the stats query.
    let with_embeddings: i64 = if !table_exists(conn, "memory_embeddings") {
        0
    } else if has_filter {
        if resolved_paths.is_empty() {
            // Empty filter resolves to zero rows — honor the same zero-stats
            // contract the other counts get from the `0 = 1` sentinel. Rebuilding
            // an IN-list from an empty resolved_paths would emit invalid
            // `IN ()` SQL and crash the whole stats query.
            0
        } else {
            let qualified_in = format!(
                "m.project_path IN ({})",
                build_in_placeholders(resolved_paths.len(), 1)
            );
            conn.query_row(
                &format!(
                    "SELECT COUNT(DISTINCT me.memory_id) FROM memory_embeddings me JOIN memories m ON me.memory_id = m.id WHERE {}",
                    qualified_in
                ),
                path_params.as_slice(),
                |r| r.get(0),
            )?
        }
    } else {
        conn.query_row(
            "SELECT COUNT(DISTINCT memory_id) FROM memory_embeddings",
            [],
            |r| r.get(0),
        )?
    };

    let categories = category_counts_for_scope(conn, scope)?;

    Ok(MemoryStats {
        total,
        active,
        permanent,
        archived,
        with_embeddings,
        categories,
    })
}

/// Category totals for the memory list. Uses the same project, status, search,
/// and archived-omission rules as `get_memories_filtered`, so a header count is
/// the number of rows that category can page through. Not limited to a page.
fn category_counts_for_scope(
    conn: &Connection,
    scope: MemoryStatsScope<'_>,
) -> Result<Vec<CategoryCount>, rusqlite::Error> {
    let exclude_archived = scope.status.is_none() && !scope.include_archived;
    let search = scope
        .search
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(id) = parse_memory_id_query(search) {
        // Same union as `get_memories_filtered`: an exact ID that passes the
        // view filters is counted even when the text search would miss it, and
        // it is not counted twice when the text search also hits it.
        let exact = query_memories(
            conn,
            scope.project,
            scope.workspace_id,
            scope.status,
            None,
            None,
            Some(MemoryIdCondition::Only(id)),
            exclude_archived,
            1,
            0,
        )?
        .into_iter()
        .next();
        if let Some(exact) = exact {
            let mut counts = aggregate_categories(
                conn,
                scope.project,
                scope.workspace_id,
                scope.status,
                search,
                Some(MemoryIdCondition::Exclude(id)),
                exclude_archived,
            )?;
            add_category_count(&mut counts, &exact.category, 1);
            return Ok(counts);
        }
    }
    aggregate_categories(
        conn,
        scope.project,
        scope.workspace_id,
        scope.status,
        search,
        None,
        exclude_archived,
    )
}

fn add_category_count(counts: &mut Vec<CategoryCount>, category: &str, extra: i64) {
    if let Some(row) = counts.iter_mut().find(|row| row.category == category) {
        row.count += extra;
    } else {
        counts.push(CategoryCount {
            category: category.to_string(),
            count: extra,
        });
    }
    counts.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.category.cmp(&right.category))
    });
}

fn aggregate_categories(
    conn: &Connection,
    project_filter: Option<&str>,
    workspace_filter: Option<i64>,
    status_filter: Option<&str>,
    search_query: Option<&str>,
    id_condition: Option<MemoryIdCondition>,
    exclude_archived: bool,
) -> Result<Vec<CategoryCount>, rusqlite::Error> {
    let raw_search = search_query.unwrap_or("").trim().to_string();
    let has_search = !raw_search.is_empty();
    let sanitized_fts = if has_search {
        let tokens: Vec<String> = raw_search
            .split_whitespace()
            .filter(|token| !token.is_empty())
            .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
            .collect();
        tokens.join(" ")
    } else {
        String::new()
    };
    let use_fts = !sanitized_fts.is_empty();
    let use_like_fallback = has_search && (!use_fts || raw_search.len() < 3);
    let like_pattern = like_contains_pattern(&raw_search);

    let mut conditions = Vec::new();
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if use_fts && !use_like_fallback {
        params.push(Box::new(sanitized_fts));
    } else if has_search {
        params.push(Box::new(like_pattern.clone()));
    }

    let resolved_paths: Vec<String> = if let Some(ws_id) = workspace_filter {
        crate::workspaces::resolve_workspace_filter_paths(conn, ws_id)?
    } else if let Some(project) = project_filter {
        resolve_paths_for_memory_filter(conn, project)?
    } else {
        Vec::new()
    };
    if !resolved_paths.is_empty() {
        let start_idx = params.len() + 1;
        for path in &resolved_paths {
            params.push(Box::new(path.clone()));
        }
        conditions.push(format!(
            "m.project_path IN ({})",
            build_in_placeholders(resolved_paths.len(), start_idx)
        ));
    } else if workspace_filter.is_some() || project_filter.is_some() {
        conditions.push("0 = 1".to_string());
    }
    if let Some(status) = status_filter {
        params.push(Box::new(status.to_string()));
        conditions.push(format!("m.status = ?{}", params.len()));
    } else if exclude_archived {
        conditions.push("m.status != 'archived'".to_string());
    }
    let mut exclude_param_pos = None;
    match id_condition {
        Some(MemoryIdCondition::Only(id)) => {
            params.push(Box::new(id));
            conditions.push(format!("m.id = ?{}", params.len()));
        }
        Some(MemoryIdCondition::Exclude(id)) => {
            exclude_param_pos = Some(params.len());
            params.push(Box::new(id));
            conditions.push(format!("m.id IS NOT ?{}", params.len()));
        }
        None => {}
    }
    let where_extra = if conditions.is_empty() {
        String::new()
    } else {
        format!("AND {}", conditions.join(" AND "))
    };

    let map_counts = |sql: &str, bound: &[Box<dyn rusqlite::types::ToSql>]| {
        let mut stmt = conn.prepare(sql)?;
        let refs: Vec<&dyn rusqlite::types::ToSql> =
            bound.iter().map(|param| param.as_ref()).collect();
        let rows = stmt.query_map(refs.as_slice(), |row| {
            Ok(CategoryCount {
                category: row.get(0)?,
                count: row.get(1)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
    };

    let grouped = |from_where: &str| {
        format!(
            "SELECT m.category, COUNT(*) AS cnt {from_where} {where_extra} GROUP BY m.category ORDER BY cnt DESC, m.category ASC"
        )
    };

    if use_fts && !use_like_fallback {
        let sql = grouped(
            "FROM memories m INNER JOIN memories_fts ON memories_fts.rowid = m.id WHERE memories_fts MATCH ?1",
        );
        match map_counts(&sql, &params) {
            Ok(counts) if !counts.is_empty() => return Ok(counts),
            Ok(empty) => {
                // An empty FTS aggregate falls back to LIKE only when FTS itself
                // matches nothing. An exclusion that removed the only FTS hit
                // must stay on FTS, or the count would include substring hits
                // the list does not show.
                let fts_has_hits = if exclude_param_pos.is_some() {
                    let mut probe: Vec<&dyn rusqlite::types::ToSql> =
                        params.iter().map(|param| param.as_ref()).collect();
                    if let Some(pos) = exclude_param_pos {
                        probe[pos] = &rusqlite::types::Null;
                    }
                    let probe_sql = format!(
                        "SELECT 1 FROM memories m INNER JOIN memories_fts ON memories_fts.rowid = m.id WHERE memories_fts MATCH ?1 {where_extra} LIMIT 1"
                    );
                    conn.prepare(&probe_sql)?
                        .query(probe.as_slice())?
                        .next()?
                        .is_some()
                } else {
                    false
                };
                if fts_has_hits {
                    return Ok(empty);
                }
            }
            Err(error) => {
                eprintln!("FTS category count failed, falling back to LIKE: {error}");
            }
        }
    } else if !has_search {
        let sql = grouped("FROM memories m WHERE 1=1");
        return map_counts(&sql, &params);
    }

    let like_sql = grouped(
        "FROM memories m WHERE (m.content LIKE ?1 ESCAPE '\\' OR m.category LIKE ?1 ESCAPE '\\')",
    );
    let mut like_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    like_params.push(Box::new(like_pattern));
    for path in &resolved_paths {
        like_params.push(Box::new(path.clone()));
    }
    if let Some(status) = status_filter {
        like_params.push(Box::new(status.to_string()));
    }
    if let Some(MemoryIdCondition::Only(id) | MemoryIdCondition::Exclude(id)) = id_condition {
        like_params.push(Box::new(id));
    }
    map_counts(&like_sql, &like_params)
}

fn mutation_race_error() -> rusqlite::Error {
    rusqlite::Error::InvalidQuery
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MemoryMutationTarget {
    project_path: String,
    category: Option<String>,
    status: Option<String>,
    expires_at: Option<i64>,
}

fn lookup_memory_mutation_target(
    conn: &Connection,
    memory_id: i64,
) -> Result<MemoryMutationTarget, rusqlite::Error> {
    conn.query_row(
        "SELECT project_path, category, status, expires_at FROM memories WHERE id = ?1",
        params![memory_id],
        |row| {
            Ok(MemoryMutationTarget {
                project_path: row.get(0)?,
                category: row.get(1)?,
                status: row.get(2)?,
                expires_at: row.get(3)?,
            })
        },
    )
}

fn fetch_memory_mutation_targets(
    conn: &Connection,
    memory_ids: &[i64],
) -> Result<HashMap<i64, MemoryMutationTarget>, rusqlite::Error> {
    if memory_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let placeholders = memory_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT id, project_path, category, status, expires_at \
         FROM memories WHERE id IN ({placeholders})"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(memory_ids.iter()), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            MemoryMutationTarget {
                project_path: row.get(1)?,
                category: row.get(2)?,
                status: row.get(3)?,
                expires_at: row.get(4)?,
            },
        ))
    })?;

    rows.collect::<Result<HashMap<_, _>, _>>()
}

/// Changing a memory's status can retire its expiry date. Making a memory
/// permanent drops the deadline (that is what permanent means, and the read
/// predicate excludes expired rows even when they are permanent); restoring an
/// already expired memory to `active` drops it too, or the restore would leave
/// the row out of injection. A future expiry on a memory that becomes `active`
/// stays: it is the memory's normal lifetime.
fn status_change_clears_expiry(new_status: &str, expires_at: Option<i64>, now_ms: i64) -> bool {
    match new_status {
        "permanent" => expires_at.is_some(),
        "active" => expires_at.is_some_and(|deadline| deadline <= now_ms),
        _ => false,
    }
}

fn fetch_memory_project_paths_in_tx(
    tx: &Transaction<'_>,
    memory_ids: &[i64],
) -> Result<HashMap<i64, String>, rusqlite::Error> {
    if memory_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let placeholders = memory_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!("SELECT id, project_path FROM memories WHERE id IN ({placeholders})");
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(memory_ids.iter()), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;

    rows.collect::<Result<HashMap<_, _>, _>>()
}

fn normalize_memory_project_identities(paths: &HashMap<i64, String>) -> HashSet<String> {
    paths
        .values()
        .map(|stored| normalize_stored_project_path(stored))
        .filter(|identity| !identity.is_empty())
        .collect()
}

fn verify_memory_project_path_unchanged(
    tx: &Transaction<'_>,
    memory_id: i64,
    expected: &str,
) -> Result<(), rusqlite::Error> {
    let current: Option<String> = tx
        .query_row(
            "SELECT project_path FROM memories WHERE id = ?1",
            params![memory_id],
            |row| row.get(0),
        )
        .optional()?;

    if current.as_deref() == Some(expected) {
        Ok(())
    } else {
        Err(mutation_race_error())
    }
}

fn verify_bulk_memory_project_paths_unchanged(
    tx: &Transaction<'_>,
    expected: &HashMap<i64, String>,
) -> Result<(), rusqlite::Error> {
    if expected.is_empty() {
        return Ok(());
    }

    let mut ids: Vec<i64> = expected.keys().copied().collect();
    ids.sort_unstable();
    let current = fetch_memory_project_paths_in_tx(tx, &ids)?;
    if current == *expected {
        Ok(())
    } else {
        Err(mutation_race_error())
    }
}

fn bump_project_memory_epoch_for_identity(
    tx: &Transaction<'_>,
    identity: &str,
) -> Result<(), rusqlite::Error> {
    if identity.is_empty() {
        return Ok(());
    }

    tx.execute(
        "INSERT INTO project_state (project_path, project_memory_epoch, project_user_profile_version, updated_at)
         VALUES (?1, 1, 0, ?2)
         ON CONFLICT(project_path) DO UPDATE SET
           project_memory_epoch = project_memory_epoch + 1,
           updated_at = excluded.updated_at",
        params![identity, now_millis()],
    )?;
    Ok(())
}

fn queue_memory_mutation(
    tx: &Transaction<'_>,
    project_path: &str,
    mutation_type: &str,
    target_memory_id: i64,
    superseded_by_id: Option<i64>,
    category: Option<&str>,
    new_content: Option<&str>,
) -> Result<(), rusqlite::Error> {
    // Store the row under the resolved identity (git:/dir:), mirroring the plugin's
    // queueMemoryMutation. The render-side filter queries by resolved identity, so a
    // raw-path row would be invisible to it. Idempotent on already-resolved paths
    // (every live memory row), defensive for any legacy raw path.
    let identity = normalize_stored_project_path(project_path);
    tx.execute(
        "INSERT INTO memory_mutation_log
           (project_path, mutation_type, target_memory_id, superseded_by_id, category, new_content, queued_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            identity,
            mutation_type,
            target_memory_id,
            superseded_by_id,
            category,
            new_content,
            now_millis()
        ],
    )?;
    Ok(())
}

fn bump_project_user_profile_version(tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
    tx.execute(
        "INSERT INTO project_state (project_path, project_memory_epoch, project_user_profile_version, updated_at)
         VALUES ('__global__', 0, 1, ?1)
         ON CONFLICT(project_path) DO UPDATE SET
           project_user_profile_version = project_user_profile_version + 1,
           updated_at = excluded.updated_at",
        params![now_millis()],
    )?;
    Ok(())
}

fn lookup_session_fact_session_id(
    conn: &Connection,
    fact_id: i64,
) -> Result<String, rusqlite::Error> {
    conn.query_row(
        "SELECT session_id FROM session_facts WHERE id = ?1",
        params![fact_id],
        |row| row.get(0),
    )
}

fn verify_session_fact_session_unchanged(
    tx: &Transaction<'_>,
    fact_id: i64,
    expected_session_id: &str,
) -> Result<(), rusqlite::Error> {
    let current: Option<String> = tx
        .query_row(
            "SELECT session_id FROM session_facts WHERE id = ?1",
            params![fact_id],
            |row| row.get(0),
        )
        .optional()?;

    if current.as_deref() == Some(expected_session_id) {
        Ok(())
    } else {
        Err(mutation_race_error())
    }
}

fn bump_session_facts_version_for_session(
    tx: &Transaction<'_>,
    session_id: &str,
) -> Result<(), rusqlite::Error> {
    tx.execute(
        "INSERT INTO session_meta (session_id, session_facts_version)
         VALUES (?1, 1)
         ON CONFLICT(session_id) DO UPDATE SET
           session_facts_version = session_facts_version + 1",
        params![session_id],
    )?;
    Ok(())
}

/// Exception-only cache invalidation for schema/cache-format upgrades and explicit clear-all UI.
/// Routine memory, user-memory, and fact mutations must use scoped version counters instead.
pub fn invalidate_all_memory_block_caches(conn: &Connection) -> Result<usize, rusqlite::Error> {
    crate::writer_diagnostics::statement("invalidate_memory_caches", || {
        conn.execute(
            "UPDATE session_meta
         SET memory_block_cache = '',
             memory_block_ids = '',
             cached_m0_bytes = NULL,
             cached_m1_bytes = NULL,
             cached_m0_max_memory_mutation_id = NULL
         WHERE memory_block_cache != ''
            OR memory_block_ids != ''
            OR cached_m0_bytes IS NOT NULL
            OR cached_m1_bytes IS NOT NULL
            OR cached_m0_max_memory_mutation_id IS NOT NULL",
            [],
        )
    })
}

pub fn update_memory_status(
    conn: &mut Connection,
    memory_id: i64,
    new_status: &str,
) -> Result<(), rusqlite::Error> {
    // Reject any status outside the canonical set before touching the DB. A
    // malformed call setting status="archive" (vs "archived") or any free string
    // would make the memory vanish from active/permanent/archived logic with no
    // valid epoch/delta interpretation.
    if !matches!(new_status, "active" | "permanent" | "archived") {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
            Some(format!(
                "Invalid memory status '{new_status}' (expected active, permanent, or archived)."
            )),
        ));
    }
    // Phase A: resolve the target row before opening a write transaction.
    let target = lookup_memory_mutation_target(conn, memory_id)?;
    // Any transition that CHANGES which memories enter or how they rank in the
    // m[0] baseline must bump the epoch to invalidate cached m[0]. That covers
    // every status change into an injectable status (`active`/`permanent`) from a
    // different status — including archived->active/permanent (restore) AND
    // active<->permanent (pin/unpin), since memory selection is permanent-first
    // under budget pressure, so pinning reorders the rendered set. Gating only on
    // archived-origin left active<->permanent invalidating nothing.
    let prior_status = target.status.as_deref();
    let into_injectable = new_status == "active" || new_status == "permanent";
    // Read the clock once: the expiry decision, the row's updated_at and the
    // deadline comparison must agree, and the comparison must match the read
    // predicate (`expires_at IS NULL OR expires_at > now`).
    let now = now_millis();
    let was_expired = target.expires_at.is_some_and(|deadline| deadline <= now);
    let clears_expiry = status_change_clears_expiry(new_status, target.expires_at, now);
    let needs_epoch_bump = into_injectable && (prior_status != Some(new_status) || was_expired);
    let project_identity = if needs_epoch_bump {
        Some(normalize_stored_project_path(&target.project_path))
    } else {
        None
    };
    let is_archive = new_status == "archived" && prior_status != Some("archived");

    // Phase B: re-check the target row, mutate, and queue/bump in one tx.
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    verify_memory_project_path_unchanged(&tx, memory_id, &target.project_path)?;
    let sql = if clears_expiry {
        "UPDATE memories SET status = ?1, updated_at = ?2, expires_at = NULL WHERE id = ?3"
    } else {
        "UPDATE memories SET status = ?1, updated_at = ?2 WHERE id = ?3"
    };
    tx.execute(sql, params![new_status, now, memory_id])?;
    // Resolve workspace fan-out INSIDE the write transaction so a concurrent
    // add-member committing between Phase A and here can't leave a new member's
    // epoch un-bumped (it would then miss this restored memory).
    let epoch_bump_identities = if let Some(ref id) = project_identity {
        Some(crate::workspaces::workspace_member_identities_for_project(
            &tx, id,
        )?)
    } else {
        None
    };
    if let Some(identities) = epoch_bump_identities.as_ref() {
        crate::workspaces::bump_epochs_for_identities(&tx, identities)?;
    } else if is_archive {
        queue_memory_mutation(
            &tx,
            &target.project_path,
            "archive",
            memory_id,
            None,
            target.category.as_deref(),
            None,
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn update_memory_content(
    conn: &mut Connection,
    memory_id: i64,
    new_content: &str,
) -> Result<(), rusqlite::Error> {
    // Phase A: resolve the target row before opening a write transaction.
    let target = lookup_memory_mutation_target(conn, memory_id)?;
    let new_hash = normalize_hash(new_content);

    // Phase B: re-check the target row, mutate, clear stale embeddings, and queue once.
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    verify_memory_project_path_unchanged(&tx, memory_id, &target.project_path)?;

    // Pre-check the UNIQUE(project_path, category, normalized_hash) constraint
    // INSIDE the Immediate transaction (no TOCTOU). If editing this memory's
    // content makes its hash match another memory in the same project+category,
    // a plain UPDATE aborts with a raw `UNIQUE constraint failed: ...` string
    // that surfaces verbatim in the dashboard toast. Mirror the TS plugin's
    // friendly message so the user knows to merge/archive the duplicate.
    // `category = ?2` (not `IS`): SQLite's UNIQUE treats NULL categories as
    // distinct (NULLs never collide), and `category = NULL` is never true — so
    // a NULL category yields no match here, exactly mirroring the constraint
    // the real UPDATE would (not) violate. Avoids a false rejection on NULL.
    let collision_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM memories
             WHERE project_path = ?1 AND category = ?2 AND normalized_hash = ?3 AND id != ?4
             LIMIT 1",
            params![target.project_path, target.category, new_hash, memory_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing_id) = collision_id {
        // SqliteFailure(_, Some(msg)) Displays as exactly `msg`, so commands.rs's
        // `.to_string()` surfaces this friendly text (not a raw SQLite error)
        // in the dashboard toast. rusqlite 0.31 has no ModuleError variant.
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
            Some(format!(
                "Memory content already exists as ID {existing_id} in this category; merge or archive the duplicate first."
            )),
        ));
    }

    tx.execute(
        "UPDATE memories SET content = ?1, normalized_hash = ?2, updated_at = ?3 WHERE id = ?4",
        params![new_content, new_hash, now_millis(), memory_id],
    )?;
    // The classify `shareable` verdict was scored against the OLD content; a
    // dashboard content edit invalidates it. Fail closed → private; the dreamer
    // re-scores later. Mirrors the plugin's updateMemoryContent. Column-guarded
    // for pre-v44 DBs.
    if memories_has_classify_columns(&tx) {
        tx.execute(
            "UPDATE memories SET shareable = 0 WHERE id = ?1",
            params![memory_id],
        )?;
    }
    tx.execute(
        "DELETE FROM memory_embeddings WHERE memory_id = ?1",
        params![memory_id],
    )?;
    queue_memory_mutation(
        &tx,
        &target.project_path,
        "update",
        memory_id,
        None,
        target.category.as_deref(),
        Some(new_content),
    )?;
    tx.commit()?;
    Ok(())
}

pub fn update_memory_category(
    conn: &mut Connection,
    memory_id: i64,
    new_category: &str,
) -> Result<(), rusqlite::Error> {
    const VALID_CATEGORIES: [&str; 5] = [
        "PROJECT_RULES",
        "ARCHITECTURE",
        "CONSTRAINTS",
        "CONFIG_VALUES",
        "NAMING",
    ];

    if !VALID_CATEGORIES.contains(&new_category) {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
            Some(format!(
                "Invalid category: {new_category}. Must be one of PROJECT_RULES, ARCHITECTURE, CONSTRAINTS, CONFIG_VALUES, NAMING."
            )),
        ));
    }

    // Phase A: resolve the target row before opening a write transaction.
    let target = lookup_memory_mutation_target(conn, memory_id)?;

    // No-op guard: changing a memory to its current category must NOT bump any
    // epoch (that would force a needless hard fold across every workspace member).
    if target.category.as_deref() == Some(new_category) {
        return Ok(());
    }

    // Phase B: re-check the target row, mutate, and bump epochs once.
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    verify_memory_project_path_unchanged(&tx, memory_id, &target.project_path)?;

    let normalized_hash: String = tx.query_row(
        "SELECT normalized_hash FROM memories WHERE id = ?1",
        params![memory_id],
        |row| row.get(0),
    )?;

    // Pre-check the UNIQUE(project_path, category, normalized_hash) constraint
    let collision_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM memories
             WHERE project_path = ?1 AND category = ?2 AND normalized_hash = ?3 AND id != ?4
             LIMIT 1",
            params![
                target.project_path,
                new_category,
                normalized_hash,
                memory_id
            ],
            |row| row.get(0),
        )
        .optional()?;

    if let Some(existing_id) = collision_id {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
            Some(format!(
                "Memory already exists as ID {existing_id} in {new_category}; merge or archive the duplicate first."
            )),
        ));
    }

    tx.execute(
        "UPDATE memories SET category = ?1, updated_at = ?2 WHERE id = ?3",
        params![new_category, now_millis(), memory_id],
    )?;

    // A category change is visibility- AND render-changing: it alters the heading
    // a memory renders under in <project-memory>, and (in a workspace) can flip a
    // foreign memory between shared and non-shared. Both change m[0] bytes, so bump
    // member epochs to force a hard fold — exactly like update_memory_status. The
    // hard fold re-renders m[0] from true memory state, so we do NOT also queue an
    // m[1] "update" delta (epoch-bump XOR delta, matching the status path). Fan-out
    // is resolved INSIDE the write tx so a concurrent add-member can't miss it.
    let project_identity = normalize_stored_project_path(&target.project_path);
    let epoch_bump_identities =
        crate::workspaces::workspace_member_identities_for_project(&tx, &project_identity)?;
    crate::workspaces::bump_epochs_for_identities(&tx, &epoch_bump_identities)?;

    tx.commit()?;
    Ok(())
}

pub fn delete_memory(conn: &mut Connection, memory_id: i64) -> Result<(), rusqlite::Error> {
    // Phase A: resolve the target row before opening a write transaction.
    let target = lookup_memory_mutation_target(conn, memory_id)?;

    // Phase B: re-check, queue before delete, then delete.
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    verify_memory_project_path_unchanged(&tx, memory_id, &target.project_path)?;
    queue_memory_mutation(
        &tx,
        &target.project_path,
        "delete",
        memory_id,
        None,
        target.category.as_deref(),
        None,
    )?;
    tx.execute(
        "DELETE FROM memory_embeddings WHERE memory_id = ?1",
        params![memory_id],
    )?;
    tx.execute("DELETE FROM memories WHERE id = ?1", params![memory_id])?;
    tx.commit()?;
    Ok(())
}

/// Bulk-update status for a set of memory IDs in one transaction.
///
/// Empty input is a no-op and returns 0 (affected rows).
pub fn bulk_update_memory_status(
    conn: &mut Connection,
    memory_ids: &[i64],
    new_status: &str,
) -> Result<usize, rusqlite::Error> {
    if memory_ids.is_empty() {
        return Ok(0);
    }

    // Phase A: one read round-trip for all target rows, then identity normalization lock-free.
    let phase_a_targets = fetch_memory_mutation_targets(conn, memory_ids)?;
    let phase_a_paths: HashMap<i64, String> = phase_a_targets
        .iter()
        .map(|(id, target)| (*id, target.project_path.clone()))
        .collect();
    // Both `active` and `permanent` re-enter the m[0] baseline, so a bulk
    // status change INTO either counts as a restore for epoch-bump purposes
    // (matches update_memory_status). Only bump for rows that ACTUALLY change:
    // a different status, or an expired deadline that this call retires and so
    // brings the row back into injection. A no-op (already in new_status with
    // no expired deadline) must not bust the epoch and force a needless
    // m[0]/m[1] rematerialization.
    let is_restore = new_status == "active" || new_status == "permanent";
    let is_archive = new_status == "archived";
    // Read the clock once: the expiry decision, the rows' updated_at and the
    // changed-path gate must all agree on it.
    let now = now_millis();
    let clear_expiry_ids: Vec<i64> = phase_a_targets
        .iter()
        .filter(|(_, target)| status_change_clears_expiry(new_status, target.expires_at, now))
        .map(|(id, _)| *id)
        .collect();
    let changed_paths: HashMap<i64, String> = phase_a_targets
        .iter()
        .filter(|(_, target)| {
            target.status.as_deref() != Some(new_status)
                || (is_restore && target.expires_at.is_some_and(|deadline| deadline <= now))
        })
        .map(|(id, target)| (*id, target.project_path.clone()))
        .collect();
    let phase_a_identities = if is_restore {
        normalize_memory_project_identities(&changed_paths)
    } else {
        HashSet::new()
    };

    let placeholders = memory_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql =
        format!("UPDATE memories SET status = ?, updated_at = ? WHERE id IN ({placeholders})");

    // Phase B: bulk re-verify, bulk update, then queue per archive or bump per restore.
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    verify_bulk_memory_project_paths_unchanged(&tx, &phase_a_paths)?;
    let affected = {
        let status_value = new_status.to_string();
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(2 + memory_ids.len());
        params_vec.push(&status_value);
        params_vec.push(&now);
        for id in memory_ids {
            params_vec.push(id);
        }
        tx.execute(&sql, params_from_iter(params_vec))?
    };
    // Retire the deadlines this call makes obsolete. The decision comes from
    // the same Phase A snapshot and `now` as the epoch gate above, so a row is
    // never cleared without its path being bumped when that changes what
    // injects.
    if !clear_expiry_ids.is_empty() {
        let clear_placeholders = clear_expiry_ids
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        tx.execute(
            &format!("UPDATE memories SET expires_at = NULL WHERE id IN ({clear_placeholders})"),
            params_from_iter(clear_expiry_ids.iter()),
        )?;
    }
    // Resolve workspace fan-out INSIDE the write transaction (same TOCTOU fix as
    // update_memory_status): a concurrent add-member must not slip a new member
    // in with a stale epoch between Phase A and the bump.
    if is_restore {
        let mut epoch_bump_identities = HashSet::new();
        for identity in &phase_a_identities {
            epoch_bump_identities.extend(
                crate::workspaces::workspace_member_identities_for_project(&tx, identity)?,
            );
        }
        crate::workspaces::bump_epochs_for_identities(&tx, &epoch_bump_identities)?;
    } else if is_archive {
        for id in memory_ids {
            if let Some(target) = phase_a_targets.get(id) {
                if target.status.as_deref() != Some("archived") {
                    queue_memory_mutation(
                        &tx,
                        &target.project_path,
                        "archive",
                        *id,
                        None,
                        target.category.as_deref(),
                        None,
                    )?;
                }
            }
        }
    }
    tx.commit()?;
    Ok(affected)
}

/// Bulk-delete memories and their embeddings in one transaction.
pub fn bulk_delete_memory(
    conn: &mut Connection,
    memory_ids: &[i64],
) -> Result<usize, rusqlite::Error> {
    if memory_ids.is_empty() {
        return Ok(0);
    }

    // Phase A: one read round-trip for all target rows, then identity normalization lock-free.
    let phase_a_targets = fetch_memory_mutation_targets(conn, memory_ids)?;
    let phase_a_paths: HashMap<i64, String> = phase_a_targets
        .iter()
        .map(|(id, target)| (*id, target.project_path.clone()))
        .collect();
    let placeholders = memory_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");

    // Phase B: bulk re-verify, queue one delete per memory, then delete.
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    verify_bulk_memory_project_paths_unchanged(&tx, &phase_a_paths)?;
    for id in memory_ids {
        if let Some(target) = phase_a_targets.get(id) {
            queue_memory_mutation(
                &tx,
                &target.project_path,
                "delete",
                *id,
                None,
                target.category.as_deref(),
                None,
            )?;
        }
    }
    {
        let sql = format!("DELETE FROM memory_embeddings WHERE memory_id IN ({placeholders})");
        tx.execute(&sql, params_from_iter(memory_ids.iter()))?;
    }
    let affected = {
        let sql = format!("DELETE FROM memories WHERE id IN ({placeholders})");
        tx.execute(&sql, params_from_iter(memory_ids.iter()))?
    };
    tx.commit()?;
    Ok(affected)
}

// ── Session queries ─────────────────────────────────────────

pub fn get_sessions(conn: &Connection) -> Result<Vec<SessionSummary>, rusqlite::Error> {
    let sql = "
        WITH comp_stats AS (
            SELECT session_id,
                   COUNT(*) AS cnt,
                   MIN(start_message) AS first_start,
                   MAX(end_message) AS last_end
            FROM compartments GROUP BY session_id
        ),
        fact_stats AS (
            SELECT session_id, COUNT(*) AS cnt FROM session_facts GROUP BY session_id
        ),
        note_stats AS (
            SELECT session_id, COUNT(*) AS cnt FROM notes WHERE type = 'session' AND status = 'active' GROUP BY session_id
        )
        SELECT
            sm.session_id,
            COALESCE(cs.cnt, 0),
            COALESCE(fs.cnt, 0),
            COALESCE(ns.cnt, 0),
            cs.first_start,
            cs.last_end,
            sm.last_response_time,
            sm.last_context_percentage,
            sm.is_subagent
        FROM session_meta sm
        LEFT JOIN comp_stats cs ON cs.session_id = sm.session_id
        LEFT JOIN fact_stats fs ON fs.session_id = sm.session_id
        LEFT JOIN note_stats ns ON ns.session_id = sm.session_id
        ORDER BY sm.last_response_time DESC NULLS LAST
    ";
    let mut stmt = conn.prepare(sql)?;
    let mut sessions: Vec<SessionSummary> = stmt
        .query_map([], |row| {
            Ok(SessionSummary {
                session_id: row.get(0)?,
                title: None,
                project_identity: None,
                compartment_count: row.get(1)?,
                fact_count: row.get(2)?,
                note_count: row.get(3)?,
                first_compartment_start: row.get(4)?,
                last_compartment_end: row.get(5)?,
                last_response_time: row.get(6)?,
                last_context_percentage: row.get(7)?,
                is_subagent: row.get::<_, i64>(8)? != 0,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    // Resolve session titles from OpenCode and project identity from the
    // recorded session_projects mapping.
    let session_info = resolve_session_info(&sessions);
    for session in &mut sessions {
        if let Some(info) = session_info.get(&session.session_id) {
            session.title = Some(info.0.clone());
            if !info.1.is_empty() {
                session.project_identity = Some(info.1.clone());
            }
        }
    }

    Ok(sessions)
}

pub fn list_opencode_sessions(filter: &SessionFilter) -> Vec<SessionRow> {
    let Some(opencode_db_path) = resolve_opencode_db_path() else {
        return Vec::new();
    };
    let Ok((conn, sessions)) = open_opencode_sessions(&opencode_db_path) else {
        return Vec::new();
    };
    sessions
        .generations
        .iter()
        .flat_map(|&generation| {
            list_opencode_sessions_for_generation(&conn, &sessions, generation, filter)
        })
        .collect()
}

fn list_opencode_sessions_for_generation(
    conn: &Connection,
    sessions: &OpenCodeSessions,
    generation: OpenCodeStoreGeneration,
    filter: &SessionFilter,
) -> Vec<SessionRow> {
    let harness = match generation {
        OpenCodeStoreGeneration::V1 => Harness::Opencode,
        OpenCodeStoreGeneration::V2 => Harness::Opencode2,
    };
    if filter.harness.is_some_and(|wanted| wanted != harness) {
        return Vec::new();
    }
    // No message-table join: the session list does not show a message count, and
    // joining/grouping the 300k+ row `message` table per call was the dominant
    // cost (a multi-hundred-ms scan that froze the UI on every History entry).
    // `session.time_updated` is the session's own last-activity timestamp.
    // Select the session's OWN directory, not just the joined project's
    // worktree: OpenCode buckets git sessions that had no remote/commit at
    // creation under the `global` project (worktree "/", empty name), so
    // `p.worktree` is "/" and basename("/") renders as "/". `s.directory` always
    // holds the real cwd for display. Project identity itself comes from the
    // recorded session-to-project mapping, not from the joined project table.
    // Exclude archived sessions: OpenCode archives a session (sets time_archived)
    // to hide it from its own list, so the dashboard mirrors that and shows only
    // live sessions. This also keeps archived rows out of the project-card session
    // counts, which read through this same path.
    let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT s.id, COALESCE(s.title, ''), COALESCE(p.name, ''), COALESCE(p.worktree, ''),
                COALESCE(s.directory, ''), s.time_updated AS last_activity
         FROM {} s
         LEFT JOIN project p ON p.id = s.project_id
         WHERE s.time_archived IS NULL",
        opencode_session_table(generation)
    )) else {
        return Vec::new();
    };

    // Look up the real `is_subagent` flag from Magic Context's session_meta
    // table for this harness. Sessions that have never been touched by the
    // plugin (very rare in practice for OpenCode sessions, since the plugin
    // tags every session on first prompt) default to `false`, matching the
    // "primary session" assumption.
    let subagent_map = load_subagent_map_for_harness(harness);
    let session_identities = load_session_identity_map();

    let rows = stmt.query_map([], |row| {
        let session_id: String = row.get(0)?;
        let title: String = row.get(1)?;
        let project_name: String = row.get(2)?;
        let worktree: String = row.get(3)?;
        let directory: String = row.get(4)?;
        let last_activity_ms: i64 = row.get(5)?;
        // Prefer the session's real directory; fall back to the project worktree
        // only when the session row has no directory (legacy rows).
        let effective_dir = if directory.is_empty() {
            &worktree
        } else {
            &directory
        };
        let identity = lookup_session_identity(&session_identities, harness, &session_id);
        let is_subagent = subagent_map.get(&session_id).copied().unwrap_or(false);
        // Friendly label: the named project wins; otherwise the directory's
        // basename. Never show a bare "/" (the global-project worktree) when the
        // session actually ran in a real directory.
        let project_display = if !project_name.is_empty() {
            project_name
        } else {
            basename(effective_dir)
        };
        Ok(SessionRow {
            harness,
            session_id,
            title,
            project_identity: identity,
            project_display,
            last_activity_ms,
            is_subagent,
        })
    });

    rows.map(|rows| {
        rows.flatten()
            .filter(|row| {
                sessions.owns(&row.session_id, generation) && session_matches_filter(row, filter)
            })
            .collect()
    })
    .unwrap_or_default()
}

fn list_pi_compatible_sessions(
    filter: &SessionFilter,
    harness: Harness,
    sessions: Vec<pi_sessions::PiSessionMeta>,
) -> Vec<SessionRow> {
    if filter.harness.is_some_and(|wanted| wanted != harness) {
        return Vec::new();
    }
    let subagent_map = load_subagent_map_for_harness(harness);
    let session_identities = load_session_identity_map();
    sessions
        .into_iter()
        .map(|meta| {
            let project_identity =
                lookup_session_identity(&session_identities, harness, &meta.session_id);
            let is_subagent = subagent_map.get(&meta.session_id).copied().unwrap_or(false);
            SessionRow {
                harness,
                session_id: meta.session_id,
                title: clean_pi_title(meta.session_name, &meta.first_message),
                project_identity,
                project_display: basename(&meta.cwd),
                last_activity_ms: meta.modified,
                is_subagent,
            }
        })
        .filter(|row| session_matches_filter(row, filter))
        .collect()
}

pub fn list_pi_sessions(filter: &SessionFilter) -> Vec<SessionRow> {
    list_pi_compatible_sessions(filter, Harness::Pi, pi_sessions::scan_pi_session_dir())
}

pub fn list_omp_sessions(filter: &SessionFilter) -> Vec<SessionRow> {
    list_pi_compatible_sessions(filter, Harness::Omp, pi_sessions::scan_omp_session_dir())
}

pub fn list_antigravity_sessions(filter: &SessionFilter) -> Vec<SessionRow> {
    if filter
        .harness
        .is_some_and(|wanted| wanted != Harness::Antigravity)
    {
        return Vec::new();
    }
    let subagent_map = load_subagent_map_for_harness(Harness::Antigravity);
    let session_identities = load_session_identity_map();
    antigravity_sessions::scan_antigravity_session_dir()
        .into_iter()
        .map(|meta| {
            let project_identity = lookup_session_identity(
                &session_identities,
                Harness::Antigravity,
                &meta.session_id,
            );
            let is_subagent = subagent_map.get(&meta.session_id).copied().unwrap_or(false);
            let project_display = if meta.cwd.is_empty() {
                String::new()
            } else {
                basename(&meta.cwd)
            };
            SessionRow {
                harness: Harness::Antigravity,
                session_id: meta.session_id,
                title: meta.title,
                project_identity,
                project_display,
                last_activity_ms: meta.updated_at_ms,
                is_subagent,
            }
        })
        .filter(|row| session_matches_filter(row, filter))
        .collect()
}

pub fn list_all_sessions(filter: SessionFilter) -> Vec<SessionRow> {
    let mut rows = Vec::new();
    rows.extend(list_opencode_sessions(&filter));
    rows.extend(list_pi_sessions(&filter));
    rows.extend(list_omp_sessions(&filter));
    rows.extend(list_antigravity_sessions(&filter));
    rows.sort_by_key(|row| std::cmp::Reverse(row.last_activity_ms));
    rows
}

pub fn list_sessions_paged(filter: SessionFilter) -> PagedSessions {
    let include_opencode = filter
        .harness
        .is_none_or(|harness| matches!(harness, Harness::Opencode | Harness::Opencode2));
    let rows = list_all_sessions(filter.clone());
    let mut page = page_session_rows(rows, filter.offset, filter.limit);
    if include_opencode {
        let resolution = resolve_opencode_db();
        if resolution.path == Path::new(":memory:") || !resolution.path.exists() {
            page.conditions
                .push(opencode_db_missing_condition(&resolution));
        }
    }
    page
}

fn page_session_rows(
    rows: Vec<SessionRow>,
    offset: Option<u32>,
    limit: Option<u32>,
) -> PagedSessions {
    let total_usize = rows.len();
    let offset_usize = offset.unwrap_or(0) as usize;
    let limit_usize = limit.map(|value| value as usize).unwrap_or(total_usize);
    let paged_rows: Vec<SessionRow> = rows
        .into_iter()
        .skip(offset_usize)
        .take(limit_usize)
        .collect();
    let consumed = offset_usize.saturating_add(paged_rows.len());

    PagedSessions {
        rows: paged_rows,
        total: total_usize as u32,
        has_more: consumed < total_usize,
        conditions: Vec::new(),
    }
}

fn session_matches_filter(row: &SessionRow, filter: &SessionFilter) -> bool {
    if let Some(identity) = filter.project_identity.as_deref() {
        if row.project_identity != identity {
            return false;
        }
    }
    if let Some(search) = filter
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let search = search.to_ascii_lowercase();
        let haystack = format!("{} {} {}", row.title, row.project_display, row.session_id)
            .to_ascii_lowercase();
        if !haystack.contains(&search) {
            return false;
        }
    }
    if let Some(want_subagent) = filter.is_subagent {
        if row.is_subagent != want_subagent {
            return false;
        }
    }
    true
}

/// Load `{session_id -> is_subagent}` from the Magic Context `session_meta`
/// table for the given harness. Returns an empty map on any DB error so a
/// missing cortexkit DB never crashes the dashboard — sessions then default
/// to `is_subagent=false` and the user simply sees no filtering until the
/// plugin's first run populates the table.
///
/// OpenCode 1.x seats that locked the harness to "opencode2" wrote the flag
/// under that label while the host store still lists the session as OpenCode.
/// Match either label so the dashboard filter still sees those rows.
fn load_subagent_map_for_harness(harness: Harness) -> std::collections::HashMap<String, bool> {
    let Some(db_path) = resolve_db_path() else {
        return HashMap::new();
    };
    static CACHE: OnceLock<Mutex<Option<SubagentMapCache>>> = OnceLock::new();
    let Ok(mut guard) = CACHE.get_or_init(|| Mutex::new(None)).lock() else {
        return HashMap::new();
    };
    let file_key = std::fs::metadata(&db_path)
        .ok()
        .as_ref()
        .and_then(broca_wal::file_identity);
    if !guard
        .as_ref()
        .is_some_and(|cache| cache.path == db_path && cache.file_key == file_key)
    {
        *guard = None;
        let Ok(conn) = open_readonly(&db_path) else {
            return HashMap::new();
        };
        *guard = Some(SubagentMapCache {
            path: db_path,
            file_key,
            conn,
            data_version: None,
            computed_at: std::time::Instant::now(),
            maps: HashMap::new(),
        });
    }
    let cache = guard.as_mut().expect("set above");
    let Ok(version) = cache
        .conn
        .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
    else {
        *guard = None;
        return HashMap::new();
    };
    // context.db is written on every Magic Context transform, so its data
    // version moves almost every poll while a session runs. `is_subagent` is
    // set when a session starts and does not change after, so a map up to
    // SUBAGENT_MAP_MAX_AGE old is kept rather than scanning `session_meta`
    // (16 MB on a busy store) once per harness per poll. OpenCode children
    // are also flagged from the OpenCode store's own parent ids, which follow
    // every poll.
    const SUBAGENT_MAP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(10);
    if cache.data_version != Some(version) && cache.computed_at.elapsed() >= SUBAGENT_MAP_MAX_AGE {
        cache.maps.clear();
    }
    if cache.maps.is_empty() {
        cache.data_version = Some(version);
        cache.computed_at = std::time::Instant::now();
    }
    let group = match harness {
        Harness::Opencode | Harness::Opencode2 => Harness::Opencode,
        other => other,
    };
    if !cache.maps.contains_key(&group) {
        let map = load_subagent_map_from_conn(&cache.conn, harness);
        cache.maps.insert(group, map);
    }
    cache.maps.get(&group).cloned().unwrap_or_default()
}

/// `load_subagent_map_for_harness`'s connection to context.db, kept between
/// polls with the maps it last read.
struct SubagentMapCache {
    path: PathBuf,
    file_key: Option<(u64, u64)>,
    conn: Connection,
    data_version: Option<i64>,
    computed_at: std::time::Instant,
    maps: HashMap<Harness, HashMap<String, bool>>,
}

fn load_subagent_map_from_conn(
    conn: &Connection,
    harness: Harness,
) -> std::collections::HashMap<String, bool> {
    use std::collections::HashMap;
    let mut map: HashMap<String, bool> = HashMap::new();
    if matches!(harness, Harness::Opencode | Harness::Opencode2) {
        let Ok(mut stmt) = conn.prepare(
            "SELECT session_id, is_subagent
             FROM session_meta
             WHERE harness IN ('opencode', 'opencode2') AND is_subagent != 0",
        ) else {
            return map;
        };
        if let Ok(rows) = stmt.query_map([], |row| {
            let sid: String = row.get(0)?;
            let flag: i64 = row.get(1)?;
            Ok((sid, flag != 0))
        }) {
            for row in rows.flatten() {
                map.insert(row.0, row.1);
            }
        }
        return map;
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT session_id, is_subagent
         FROM session_meta
         WHERE harness = ?1 AND is_subagent != 0",
    ) else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([harness.as_str()], |row| {
        let sid: String = row.get(0)?;
        let flag: i64 = row.get(1)?;
        Ok((sid, flag != 0))
    }) {
        for row in rows.flatten() {
            map.insert(row.0, row.1);
        }
    }
    map
}

/// OpenCode writes `session.parent_id` synchronously when it spawns a task
/// child. That column is the host's structural subagent signal and is present
/// even when Magic Context has no `session_meta` row yet (or the row was
/// mislabelled). Empty-string parent_id is treated as primary, matching the
/// plugin fallback. Served from `OpenCodeListCache`, which tracks parents as
/// it follows the session table, instead of a full scan per poll.
fn load_opencode_store_child_session_ids() -> HashSet<String> {
    with_opencode_list_cache(|cache| cache.child_session_ids(std::time::Instant::now()))
        .unwrap_or_default()
}

fn mark_opencode_store_children_as_subagents(flags: &mut HashMap<(Harness, String), bool>) {
    for session_id in load_opencode_store_child_session_ids() {
        flags.insert((Harness::Opencode, session_id.clone()), true);
        flags.insert((Harness::Opencode2, session_id), true);
    }
}

pub fn get_session_detail(
    conn: Option<&Connection>,
    harness: Harness,
    session_id: &str,
) -> Result<Option<SessionDetail>, rusqlite::Error> {
    match harness {
        Harness::Opencode | Harness::Opencode2 => get_opencode_session_detail(conn, session_id),
        Harness::Pi | Harness::Omp => Ok(get_pi_session_detail(conn, harness, session_id)),
        Harness::Antigravity => Ok(get_antigravity_session_detail(conn, session_id)),
        Harness::ClaudeCode | Harness::Codex | Harness::Broca => Ok(None),
    }
}

/// Lazy message-list fetch for the Messages tab. Separated from
/// `get_session_detail` so opening a session doesn't pay the cost of
/// JSON-extracting role + aggregating `part` text for tens of thousands of
/// rows when the user lands on Compartments. Pi side reuses the mtime-cached
/// JSONL view, so a second call after `get_session_detail` is essentially free.
pub fn get_session_messages(
    harness: Harness,
    session_id: &str,
) -> Result<Vec<SessionMessageRow>, rusqlite::Error> {
    match harness {
        Harness::Opencode | Harness::Opencode2 => {
            let Some(opencode_db_path) = resolve_opencode_db_path() else {
                return Ok(Vec::new());
            };
            let (conn, sessions) = open_opencode_sessions(&opencode_db_path)?;
            match sessions.owner(session_id) {
                Some(generation) => load_opencode_messages(&conn, generation, session_id),
                None => Ok(Vec::new()),
            }
        }
        Harness::Pi | Harness::Omp => {
            let Some(path) = find_pi_session_path_for_harness(harness, session_id) else {
                return Ok(Vec::new());
            };
            let Some(detail) = pi_sessions::read_pi_session_detail(&path) else {
                return Ok(Vec::new());
            };
            Ok(detail
                .messages
                .iter()
                .map(|message| SessionMessageRow {
                    message_id: message.entry_id.clone(),
                    timestamp_ms: message.timestamp_ms,
                    role: message.role.clone(),
                    text_preview: message.text_preview.clone(),
                })
                .collect())
        }
        Harness::Antigravity => {
            let Some(path) = antigravity_sessions::find_antigravity_session_path(session_id) else {
                return Ok(Vec::new());
            };
            Ok(antigravity_sessions::read_antigravity_messages(&path)
                .into_iter()
                .map(|message| SessionMessageRow {
                    message_id: message.entry_id,
                    timestamp_ms: message.timestamp_ms,
                    role: message.role,
                    text_preview: message.text_preview,
                })
                .collect())
        }
        Harness::ClaudeCode | Harness::Codex | Harness::Broca => Ok(Vec::new()),
    }
}

pub fn get_opencode_session_detail(
    conn: Option<&Connection>,
    session_id: &str,
) -> Result<Option<SessionDetail>, rusqlite::Error> {
    let Some(opencode_db_path) = resolve_opencode_db_path() else {
        return Ok(None);
    };
    let (oc_conn, sessions) = open_opencode_sessions(&opencode_db_path)?;
    let Some(generation) = sessions.owner(session_id) else {
        return Ok(None);
    };
    let row = oc_conn.query_row(
        &format!(
            "SELECT s.id, COALESCE(s.title, ''), COALESCE(p.name, ''), COALESCE(p.worktree, ''),
                COALESCE(s.directory, ''),
                COALESCE(json_object('id', s.id, 'title', s.title, 'directory', s.directory), '{{}}')
         FROM {} s LEFT JOIN project p ON p.id = s.project_id WHERE s.id = ?1",
            opencode_session_table(generation)
        ),
        [session_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        },
    );
    let Ok((session_id, title, project_name, worktree, directory, data_json)) = row else {
        return Ok(None);
    };
    // Prefer s.directory over p.worktree for identity/display: OpenCode buckets
    // git-repo sessions that had no remote/commit at creation under the `global`
    // project (worktree "/"), and the plugin keys identity off session.directory —
    // using worktree here would mis-resolve and show "/". Worktree is the fallback.
    let effective_dir = if directory.is_empty() {
        worktree.clone()
    } else {
        directory
    };

    // Cheap row counts for badge rendering. Both are O(rows-in-session) at
    // worst but use only INTEGER aggregates (no JSON extraction or part-table
    // join), so they're <20ms even for 37k-message sessions.
    let (harness, message_table, cache_predicate) = match generation {
        OpenCodeStoreGeneration::V1 => (
            Harness::Opencode,
            "message",
            "json_extract(data, '$.role') = 'assistant' AND COALESCE(CAST(json_extract(data, '$.tokens.total') AS INTEGER), 0) > 0",
        ),
        OpenCodeStoreGeneration::V2 => (
            Harness::Opencode2,
            "session_message",
            "type = 'assistant' AND json_extract(data, '$.tokens') IS NOT NULL",
        ),
    };
    let messages_count_sql = format!("SELECT COUNT(*) FROM {message_table} WHERE session_id = ?1");
    let messages_count: i64 = oc_conn
        .query_row(&messages_count_sql, [&session_id], |row| row.get(0))
        .unwrap_or(0);
    let cache_events_count_sql =
        format!("SELECT COUNT(*) FROM {message_table} WHERE session_id = ?1 AND {cache_predicate}");
    let cache_events_count: i64 = oc_conn
        .query_row(&cache_events_count_sql, [&session_id], |row| row.get(0))
        .unwrap_or(0);

    let compartments = conn
        .map(|c| get_compartments(c, &session_id))
        .transpose()?
        .unwrap_or_default();
    let facts = conn
        .map(|c| get_session_facts(c, &session_id))
        .transpose()?
        .unwrap_or_default();
    let notes = conn
        .map(|c| get_session_notes(c, &session_id))
        .transpose()?
        .unwrap_or_default();
    let meta = conn
        .map(|c| get_session_meta(c, &session_id))
        .transpose()?
        .flatten();
    let historian_runs = conn
        .map(|c| count_historian_runs(c, &session_id))
        .unwrap_or(0);
    let token_breakdown = conn
        .map(|c| get_context_token_breakdown(c, &session_id))
        .transpose()?
        .flatten();

    let session_identities = load_session_identity_map();
    let project_identity = lookup_session_identity(&session_identities, harness, &session_id);

    Ok(Some(SessionDetail {
        harness,
        session_id,
        title,
        project_identity,
        project_display: if project_name.is_empty() {
            basename(&effective_dir)
        } else {
            project_name
        },
        project_path: (!effective_dir.is_empty()).then_some(effective_dir),
        opencode_session_json: serde_json::from_str(&data_json).ok(),
        pi_jsonl_path: None,
        messages_count,
        cache_events_count,
        historian_runs,
        compartments,
        facts,
        notes,
        meta,
        token_breakdown,
        pi_compaction_entries: Vec::new(),
    }))
}

fn load_opencode_messages(
    conn: &Connection,
    generation: OpenCodeStoreGeneration,
    session_id: &str,
) -> Result<Vec<SessionMessageRow>, rusqlite::Error> {
    // OpenCode stores message metadata (role, time, agent, model) on the `message` table
    // but the actual text content lives in the separate `part` table joined by `message_id`.
    // Each part has its own JSON shape — `type=text` parts have a `text` field; other types
    // (`tool`, `step-start`, `step-finish`, `reasoning`, `file`) are not user-visible content.
    //
    // We aggregate text parts per message via GROUP_CONCAT for a single round-trip query
    // instead of N+1. Parts are ordered by `time_created` then `id` to preserve sequence.
    //
    // The `||` operator concatenates SQL strings; `||` with NULL produces NULL, so we wrap
    // json_extract in COALESCE to handle non-text parts (which return NULL for `$.text`).
    let sql = match generation {
        OpenCodeStoreGeneration::V1 => {
            "SELECT
                CAST(m.id AS TEXT),
                m.time_created,
                COALESCE(CAST(json_extract(m.data, '$.role') AS TEXT), ''),
                m.data,
                COALESCE(
                    (SELECT GROUP_CONCAT(json_extract(p.data, '$.text'), ' ')
                     FROM part p
                     WHERE p.message_id = m.id
                       AND json_extract(p.data, '$.type') = 'text'
                       AND json_extract(p.data, '$.text') IS NOT NULL),
                    ''
                ) AS aggregated_text
             FROM message m
             WHERE m.session_id = ?1
             ORDER BY m.time_created ASC"
        }
        OpenCodeStoreGeneration::V2 => {
            "SELECT
                CAST(m.id AS TEXT),
                m.time_created,
                CASE WHEN m.type = 'assistant' THEN 'assistant' ELSE 'user' END,
                m.data,
                '' AS aggregated_text
             FROM session_message m
             WHERE m.session_id = ?1
               AND m.type NOT IN ('idle', 'agent-switched', 'model-switched', 'location-switched')
             ORDER BY m.seq ASC"
        }
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([session_id], |row| {
        let aggregated_text: String = row.get(4)?;
        // Use aggregated parts text when present; fall back to legacy in-message content
        // (covers any future schema variants where text might live on the message row).
        let text_preview = if aggregated_text.is_empty() {
            let raw_string: String = row.get(3)?;
            let data = serde_json::from_str(&raw_string).unwrap_or_default();
            preview_from_json(&data)
        } else {
            normalize_preview(&aggregated_text)
        };
        Ok(SessionMessageRow {
            message_id: row.get(0)?,
            timestamp_ms: row.get(1)?,
            role: row.get(2)?,
            text_preview,
        })
    })?;
    rows.collect()
}

/// Resolve a clean Pi session title.
///
/// Pi sessions migrated from OpenCode have a synthetic first user message that begins
/// with `<!-- migrated from OpenCode session ... -->`. When no explicit `session.name`
/// is present, that banner leaks through as the displayed title. Strip the comment +
/// boilerplate and use whatever real text follows it (often empty in practice). If
/// nothing useful remains, fall back to a short, readable placeholder.
fn clean_pi_title(session_name: Option<String>, first_message: &str) -> String {
    if let Some(name) = session_name.filter(|n| !n.trim().is_empty()) {
        return name;
    }
    let trimmed = first_message.trim_start();
    if !trimmed.starts_with("<!--") {
        return first_message.to_string();
    }
    // Strip a single `<!-- ... -->` HTML comment, then the migration boilerplate sentence
    // that the migrate command always appends after the comment.
    let after_comment = trimmed
        .find("-->")
        .map(|idx| trimmed[idx + 3..].trim_start().to_string())
        .unwrap_or_default();
    const MIGRATION_BOILERPLATE: &str = "The following conversation was migrated from a different harness. Reasoning context from prior turns may be incomplete; tool calls reference tools that may not exist in this environment.";
    let stripped = after_comment
        .strip_prefix(MIGRATION_BOILERPLATE)
        .map(|rest| rest.trim_start().to_string())
        .unwrap_or(after_comment);
    if stripped.trim().is_empty() {
        "Migrated session".to_string()
    } else {
        stripped
    }
}

/// Normalize and truncate text for preview: collapse whitespace, drop control characters,
/// and cap at 500 chars. Mirrors `preview_from_json` final pass for consistency.
fn normalize_preview(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(500)
        .collect()
}

fn find_pi_session_path_for_harness(
    harness: Harness,
    session_id: &str,
) -> Option<std::path::PathBuf> {
    let sessions = match harness {
        Harness::Pi => pi_sessions::scan_pi_session_dir(),
        Harness::Omp => pi_sessions::scan_omp_session_dir(),
        _ => return None,
    };
    sessions
        .into_iter()
        .find(|meta| meta.session_id == session_id)
        .map(|meta| meta.jsonl_path)
}

fn get_antigravity_session_detail(
    conn: Option<&Connection>,
    session_id: &str,
) -> Option<SessionDetail> {
    let path = antigravity_sessions::find_antigravity_session_path(session_id)?;
    let detail = antigravity_sessions::read_antigravity_session_detail(&path)?;
    let messages_count = detail.messages.len() as i64;
    let cache_events_count = detail
        .cache_events
        .iter()
        .filter(|event| {
            event.input_tokens > 0 || event.cache_read_tokens > 0 || event.output_tokens > 0
        })
        .count() as i64;

    let mut compartments = conn
        .and_then(|c| get_compartments(c, session_id).ok())
        .unwrap_or_default();
    let boundary_ids: Vec<String> = compartments
        .iter()
        .flat_map(|compartment| {
            [
                compartment.start_message_id.as_deref(),
                compartment.end_message_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            .map(str::to_owned)
        })
        .collect();
    let entry_times = antigravity_sessions::read_antigravity_entry_times(&path, &boundary_ids);
    for compartment in &mut compartments {
        compartment.start_time = compartment
            .start_message_id
            .as_ref()
            .and_then(|id| entry_times.get(id).copied());
        compartment.end_time = compartment
            .end_message_id
            .as_ref()
            .and_then(|id| entry_times.get(id).copied());
    }
    let facts = conn
        .and_then(|c| get_session_facts(c, session_id).ok())
        .unwrap_or_default();
    let notes = conn
        .and_then(|c| get_session_notes(c, session_id).ok())
        .unwrap_or_default();
    let meta = conn
        .and_then(|c| get_session_meta(c, session_id).ok())
        .flatten();
    let historian_runs = conn
        .map(|c| count_historian_runs(c, session_id))
        .unwrap_or(0);
    let token_breakdown = conn
        .and_then(|c| get_context_token_breakdown(c, session_id).ok())
        .flatten();
    let session_identities = load_session_identity_map();
    let project_identity =
        lookup_session_identity(&session_identities, Harness::Antigravity, session_id);
    let project_display = if detail.meta.cwd.is_empty() {
        String::new()
    } else {
        basename(&detail.meta.cwd)
    };
    Some(SessionDetail {
        harness: Harness::Antigravity,
        session_id: detail.meta.session_id.clone(),
        title: detail.meta.title.clone(),
        project_identity,
        project_display,
        project_path: (!detail.meta.cwd.is_empty()).then_some(detail.meta.cwd.clone()),
        opencode_session_json: None,
        pi_jsonl_path: Some(detail.meta.transcript_path.to_string_lossy().to_string()),
        messages_count,
        cache_events_count,
        historian_runs,
        compartments,
        facts,
        notes,
        meta,
        token_breakdown,
        pi_compaction_entries: Vec::new(),
    })
}

pub fn get_pi_session_detail(
    conn: Option<&Connection>,
    harness: Harness,
    session_id: &str,
) -> Option<SessionDetail> {
    let path = find_pi_session_path_for_harness(harness, session_id)?;
    let detail = pi_sessions::read_pi_session_detail(&path)?;
    let title = clean_pi_title(detail.meta.session_name.clone(), &detail.meta.first_message);

    // Counts come from the already-parsed (and mtime-cached) JSONL view, so
    // they're free. `cache_events_count` matches `get_pi_session_cache_events`
    // filter exactly: assistant messages with usage.total > 0.
    let messages_count = detail.messages.len() as i64;
    let cache_events_count = detail
        .messages
        .iter()
        .filter(|m| m.role == "assistant")
        .filter(|m| m.usage.as_ref().is_some_and(|u| u.total > 0))
        .count() as i64;

    let mut compartments = conn
        .and_then(|c| get_compartments(c, session_id).ok())
        .unwrap_or_default();
    let boundary_ids: Vec<String> = compartments
        .iter()
        .flat_map(|compartment| {
            [
                compartment.start_message_id.as_deref(),
                compartment.end_message_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            .map(str::to_owned)
        })
        .collect();
    let entry_times = pi_sessions::read_pi_entry_times(&path, &boundary_ids);
    for compartment in &mut compartments {
        compartment.start_time = compartment
            .start_message_id
            .as_ref()
            .and_then(|id| entry_times.get(id).copied());
        compartment.end_time = compartment
            .end_message_id
            .as_ref()
            .and_then(|id| entry_times.get(id).copied());
    }
    let facts = conn
        .and_then(|c| get_session_facts(c, session_id).ok())
        .unwrap_or_default();
    let notes = conn
        .and_then(|c| get_session_notes(c, session_id).ok())
        .unwrap_or_default();
    let meta = conn
        .and_then(|c| get_session_meta(c, session_id).ok())
        .flatten();
    let historian_runs = conn
        .map(|c| count_historian_runs(c, session_id))
        .unwrap_or(0);
    let token_breakdown = conn
        .and_then(|c| get_context_token_breakdown(c, session_id).ok())
        .flatten();
    let session_identities = load_session_identity_map();
    let project_identity = lookup_session_identity(&session_identities, harness, session_id);
    Some(SessionDetail {
        harness,
        session_id: detail.meta.session_id.clone(),
        title,
        project_identity,
        project_display: basename(&detail.meta.cwd),
        project_path: (!detail.meta.cwd.is_empty()).then_some(detail.meta.cwd.clone()),
        opencode_session_json: None,
        pi_jsonl_path: Some(detail.meta.jsonl_path.to_string_lossy().to_string()),
        messages_count,
        cache_events_count,
        historian_runs,
        compartments,
        facts,
        notes,
        meta,
        token_breakdown,
        pi_compaction_entries: detail.compaction_entries.clone(),
    })
}

fn preview_from_json(value: &serde_json::Value) -> String {
    fn content_text(value: &serde_json::Value) -> String {
        if let Some(text) = value.as_str() {
            return text.to_string();
        }
        if let Some(parts) = value.as_array() {
            return parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string)
                })
                .collect::<Vec<_>>()
                .join(" ");
        }
        String::new()
    }
    let text = value
        .get("content")
        .map(content_text)
        .or_else(|| value.get("parts").map(content_text))
        .unwrap_or_default();
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(500)
        .collect()
}

/// Look up OpenCode session titles and any project identities recorded for the
/// sessions. Missing rows return an empty identity so callers can degrade without
/// re-deriving it.
fn resolve_session_info(
    sessions: &[SessionSummary],
) -> std::collections::HashMap<String, (String, String)> {
    let mut result = HashMap::new();
    if sessions.is_empty() {
        return result;
    }

    let Some(opencode_db) = resolve_opencode_db_path() else {
        return result;
    };

    let (conn, resolved) = match open_opencode_sessions(&opencode_db) {
        Ok(value) => value,
        Err(_) => return result,
    };
    let session_identities = load_session_identity_map();
    for &generation in &resolved.generations {
        let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT s.id, COALESCE(s.title, '') FROM {} s",
            opencode_session_table(generation)
        )) else {
            continue;
        };
        let harness = match generation {
            OpenCodeStoreGeneration::V1 => Harness::Opencode,
            OpenCodeStoreGeneration::V2 => Harness::Opencode2,
        };
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for (session_id, title) in rows.flatten() {
                if !resolved.owns(&session_id, generation) {
                    continue;
                }
                let identity = lookup_session_identity(&session_identities, harness, &session_id);
                result.insert(session_id, (title, identity));
            }
        };
    }

    result
}

pub fn get_compartments(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<Compartment>, rusqlite::Error> {
    // v2 tiered compartments: read the paraphrase tiers (p1–p4), the
    // decay-rate `importance`, and `episode_type` directly off the row.
    // `legacy=1` rows predate the tiered format (p1–p4 NULL) and render
    // degraded on the frontend. `content` mirrors p1 for v2 rows.
    let mut stmt = conn.prepare(
        "SELECT c.id, c.session_id, c.sequence, c.start_message, c.end_message,
                c.start_message_id, c.end_message_id, c.title, c.content, c.created_at,
                c.importance, c.episode_type, c.p1, c.p2, c.p3, c.p4, c.legacy
         FROM compartments c
         WHERE c.session_id = ?1
         ORDER BY c.sequence DESC",
    )?;
    let mut compartments: Vec<Compartment> = stmt
        .query_map(rusqlite::params![session_id], |row| {
            Ok(Compartment {
                id: row.get(0)?,
                session_id: row.get(1)?,
                sequence: row.get(2)?,
                start_message: row.get(3)?,
                end_message: row.get(4)?,
                start_message_id: row.get(5)?,
                end_message_id: row.get(6)?,
                title: row.get(7)?,
                content: row.get(8)?,
                created_at: row.get(9)?,
                start_time: None,
                end_time: None,
                importance: row.get::<_, Option<i64>>(10)?.unwrap_or(50),
                episode_type: row.get(11)?,
                p1: row.get(12)?,
                p2: row.get(13)?,
                p3: row.get(14)?,
                p4: row.get(15)?,
                legacy: row.get::<_, Option<i64>>(16)?.unwrap_or(0),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    // Resolve message timestamps from OpenCode DB
    if let Some(opencode_db_path) = resolve_opencode_db_path() {
        if let Ok((oc_conn, resolved)) = open_opencode_sessions(&opencode_db_path) {
            if let Some(generation) = resolved.owner(session_id) {
                fill_opencode_compartment_times(&oc_conn, generation, &mut compartments);
            }
        }
    }

    Ok(compartments)
}

fn fill_opencode_compartment_times(
    conn: &Connection,
    generation: OpenCodeStoreGeneration,
    compartments: &mut [Compartment],
) {
    let boundary_ids: HashSet<&str> = compartments
        .iter()
        .flat_map(|comp| {
            [
                comp.start_message_id.as_deref(),
                comp.end_message_id.as_deref(),
            ]
        })
        .flatten()
        .collect();
    if boundary_ids.is_empty() {
        return;
    }
    let message_table = match generation {
        OpenCodeStoreGeneration::V1 => "message",
        OpenCodeStoreGeneration::V2 => "session_message",
    };
    // Pass the entire boundary set in one parameter so long sessions do not hit
    // SQLite's bind-variable limit. The message ID index handles the lookups.
    let sql = format!(
        "SELECT id, time_created FROM {message_table}
         WHERE id IN (SELECT value FROM json_each(?1))"
    );
    let Ok(ids_json) = serde_json::to_string(&boundary_ids) else {
        return;
    };
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return;
    };
    let Ok(rows) = stmt.query_map([ids_json], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    }) else {
        return;
    };
    let times: HashMap<_, _> = rows.flatten().collect();
    for comp in compartments {
        comp.start_time = comp
            .start_message_id
            .as_ref()
            .and_then(|id| times.get(id).copied());
        comp.end_time = comp
            .end_message_id
            .as_ref()
            .and_then(|id| times.get(id).copied());
    }
}

pub fn get_session_facts(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<SessionFact>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, category, content, created_at, updated_at
         FROM session_facts WHERE session_id = ?1 ORDER BY category, created_at DESC",
    )?;
    let rows = stmt.query_map(rusqlite::params![session_id], |row| {
        Ok(SessionFact {
            id: row.get(0)?,
            session_id: row.get(1)?,
            category: row.get(2)?,
            content: row.get(3)?,
            created_at: row.get(4)?,
            updated_at: row.get(5)?,
        })
    })?;
    rows.collect()
}

fn note_select_columns(conn: &Connection) -> Option<String> {
    if !table_exists(conn, "notes") {
        return None;
    }
    let required = [
        "id",
        "type",
        "status",
        "content",
        "session_id",
        "project_path",
        "surface_condition",
        "created_at",
        "updated_at",
    ];
    if !table_has_columns(conn, "notes", &required) {
        return None;
    }

    let late = |column: &str| {
        if table_has_column(conn, "notes", column) {
            column.to_string()
        } else {
            format!("NULL AS {column}")
        }
    };

    Some(format!(
        "id, type, status, content, session_id, project_path, surface_condition, \
         created_at, updated_at, {}, {}, {}",
        late("last_checked_at"),
        late("ready_at"),
        late("ready_reason")
    ))
}

fn map_note_row(row: &rusqlite::Row<'_>) -> Result<Note, rusqlite::Error> {
    Ok(Note {
        id: row.get(0)?,
        note_type: row.get(1)?,
        status: row.get(2)?,
        content: row.get(3)?,
        session_id: row.get(4)?,
        project_path: row.get(5)?,
        surface_condition: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        last_checked_at: row.get(9)?,
        ready_at: row.get(10)?,
        ready_reason: row.get(11)?,
    })
}

pub fn get_session_notes(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<Note>, rusqlite::Error> {
    let Some(columns) = note_select_columns(conn) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT {columns}
         FROM notes WHERE session_id = ?1 AND type = 'session' AND status = 'active'
         ORDER BY created_at DESC"
    ))?;
    let rows = stmt.query_map(rusqlite::params![session_id], map_note_row)?;
    rows.collect()
}

pub fn update_session_fact(
    conn: &mut Connection,
    fact_id: i64,
    content: &str,
) -> Result<usize, rusqlite::Error> {
    // Phase A: read the fact's owning session before opening the transaction.
    let session_id = lookup_session_fact_session_id(conn, fact_id)?;

    // Phase B: re-check the owner, mutate, and bump session_facts_version together.
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    verify_session_fact_session_unchanged(&tx, fact_id, &session_id)?;
    let affected = tx.execute(
        "UPDATE session_facts SET content = ?1, updated_at = ?2 WHERE id = ?3",
        params![content, now_millis(), fact_id],
    )?;
    if affected > 0 {
        bump_session_facts_version_for_session(&tx, &session_id)?;
    }
    tx.commit()?;
    Ok(affected)
}

pub fn delete_session_fact(conn: &mut Connection, fact_id: i64) -> Result<usize, rusqlite::Error> {
    // Phase A: read the fact's owning session before opening the transaction.
    let session_id = lookup_session_fact_session_id(conn, fact_id)?;

    // Phase B: re-check, bump before delete, then delete.
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    verify_session_fact_session_unchanged(&tx, fact_id, &session_id)?;
    bump_session_facts_version_for_session(&tx, &session_id)?;
    let affected = tx.execute("DELETE FROM session_facts WHERE id = ?1", params![fact_id])?;
    tx.commit()?;
    Ok(affected)
}

pub fn update_note(
    conn: &Connection,
    note_id: i64,
    content: &str,
) -> Result<usize, rusqlite::Error> {
    crate::writer_diagnostics::statement("update_note", || {
        conn.execute(
            "UPDATE notes SET content = ?1, updated_at = ?2 WHERE id = ?3",
            rusqlite::params![content, chrono::Utc::now().timestamp_millis(), note_id],
        )
    })
}

pub fn delete_note(conn: &Connection, note_id: i64) -> Result<usize, rusqlite::Error> {
    crate::writer_diagnostics::statement("delete_note", || {
        conn.execute(
            "DELETE FROM notes WHERE id = ?1",
            rusqlite::params![note_id],
        )
    })
}

pub fn dismiss_note(conn: &Connection, note_id: i64) -> Result<usize, rusqlite::Error> {
    crate::writer_diagnostics::statement("dismiss_note", || {
        conn.execute(
            "UPDATE notes SET status = 'dismissed', updated_at = ?1 WHERE id = ?2",
            rusqlite::params![chrono::Utc::now().timestamp_millis(), note_id],
        )
    })
}

pub fn get_smart_notes(
    conn: &Connection,
    project_path: &str,
) -> Result<Vec<Note>, rusqlite::Error> {
    let Some(columns) = note_select_columns(conn) else {
        return Ok(Vec::new());
    };
    // Smart notes are stored under the resolved project identity; resolve the
    // filter to all stored paths that normalize to it so symlinked / legacy raw
    // paths still surface (mirrors the memories + key-files path resolution).
    let paths = resolve_paths_for_table_filter(conn, "notes", project_path)?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = build_in_placeholders(paths.len(), 1);
    let mut stmt = conn.prepare(&format!(
        "SELECT {columns}
         FROM notes
         WHERE project_path IN ({placeholders}) AND type = 'smart' AND status != 'dismissed'
         ORDER BY created_at ASC"
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(paths.iter()), map_note_row)?;
    rows.collect()
}

pub fn get_session_meta(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<SessionMetaRow>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT session_id, last_response_time, cache_ttl, counter, last_nudge_tokens,
                last_nudge_band, is_subagent, last_context_percentage, last_input_tokens,
                compartment_in_progress, system_prompt_hash,
                memory_block_count, COALESCE(new_work_tokens, 0), COALESCE(total_input_tokens, 0)
         FROM session_meta WHERE session_id = ?1",
    )?;
    let mut rows = stmt.query_map(rusqlite::params![session_id], |row| {
        Ok(SessionMetaRow {
            session_id: row.get(0)?,
            last_response_time: row.get(1)?,
            cache_ttl: row.get(2)?,
            counter: row.get(3)?,
            last_nudge_tokens: row.get(4)?,
            last_nudge_band: row.get::<_, String>(5)?,
            is_subagent: row.get::<_, i64>(6)? != 0,
            last_context_percentage: row.get(7)?,
            last_input_tokens: row.get(8)?,
            compartment_in_progress: row.get::<_, i64>(9)? != 0,
            system_prompt_hash: row.get(10)?,
            memory_block_count: row.get(11)?,
            new_work_tokens: row.get(12)?,
            total_input_tokens: row.get(13)?,
        })
    })?;
    match rows.next() {
        Some(Ok(row)) => Ok(Some(row)),
        Some(Err(e)) => Err(e),
        None => Ok(None),
    }
}

pub fn get_subagent_totals_by_subagent(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<SubagentTotals>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT subagent, COUNT(*), COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(output_tokens), 0), COALESCE(SUM(cache_read_tokens), 0),
                COALESCE(SUM(cache_write_tokens), 0)
         FROM subagent_invocations
         WHERE session_id = ?1
         GROUP BY subagent
         ORDER BY subagent",
    )?;
    let rows = stmt.query_map(rusqlite::params![session_id], |row| {
        Ok(SubagentTotals {
            subagent: row.get(0)?,
            invocations: row.get(1)?,
            total_input: row.get(2)?,
            total_output: row.get(3)?,
            total_cache_read: row.get(4)?,
            total_cache_write: row.get(5)?,
        })
    })?;
    rows.collect()
}

// ── Dreamer queries ─────────────────────────────────────────

pub fn get_task_schedule_state(
    conn: &Connection,
) -> Result<Vec<TaskScheduleEntry>, rusqlite::Error> {
    if !table_exists(conn, "task_schedule_state") {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT project_path, task, last_run_at, next_due_at, last_status, last_error, retry_count
         FROM task_schedule_state ORDER BY project_path, task",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(TaskScheduleEntry {
            project_path: row.get(0)?,
            task: row.get(1)?,
            last_run_at: row.get(2)?,
            next_due_at: row.get(3)?,
            last_status: row.get(4)?,
            last_error: row.get(5)?,
            retry_count: row.get(6)?,
        })
    })?;
    rows.collect()
}

/// One project's stored scheduler state, keyed by task. Used for last-run status
/// only — NOT for the displayed schedule (which comes from the effective config).
struct StoredTaskState {
    schedule: Option<String>,
    last_run_at: Option<i64>,
    next_due_at: Option<i64>,
    last_status: Option<String>,
    last_error: Option<String>,
    retry_count: i64,
}

/// Assemble the dreamer page's project-card view.
///
/// CRITICAL: the displayed schedule is the EFFECTIVE CONFIGURED schedule (global
/// config merged with any per-project override), NOT the per-project
/// task_schedule_state snapshot. The snapshot is written only when a project is
/// actively swept, so a dormant project carries a STALE schedule from whenever it
/// was last touched (e.g. an old 6-task `0 2 * * *` era) — which made inherited
/// projects show different task counts and stale "next" times. We render the
/// canonical task set with effective schedules (consistent across all inherited
/// projects) and use the snapshot purely for last-run status + a next-due that we
/// only trust when the snapshot's schedule still matches what we display.
pub fn get_dreamer_projects(conn: &Connection) -> Result<Vec<DreamerProject>, rusqlite::Error> {
    if !table_exists(conn, "task_schedule_state") {
        return Ok(Vec::new());
    }
    // 1. Stored scheduler state, grouped identity → task → state.
    let mut stmt = conn.prepare(
        "SELECT project_path, task, schedule, last_run_at, next_due_at, last_status, last_error, retry_count
         FROM task_schedule_state",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            StoredTaskState {
                schedule: row.get(2)?,
                last_run_at: row.get(3)?,
                next_due_at: row.get(4)?,
                last_status: row.get(5)?,
                last_error: row.get(6)?,
                retry_count: row.get(7)?,
            },
        ))
    })?;

    let mut state_by_identity: std::collections::BTreeMap<
        String,
        HashMap<String, StoredTaskState>,
    > = std::collections::BTreeMap::new();
    for row in rows {
        let (stored_path, task, state) = row?;
        let identity = normalize_stored_project_path(&stored_path);
        if identity.is_empty() {
            continue;
        }
        state_by_identity
            .entry(identity)
            .or_default()
            .insert(task, state);
    }

    // 2. identity → (label, worktree) via the same enumeration the picker uses.
    let identity_to_row: HashMap<String, ProjectRow> = enumerate_projects_filtered(None)
        .into_iter()
        .map(|row| (row.identity.clone(), row))
        .collect();

    // 2b. Reverse map identity → real directory from session.directory, so
    // `dir:<hash>` identities (non-git dirs OpenCode buckets under `global`,
    // invisible to the worktree-based enumeration) resolve to their real path.
    let dir_by_identity = session_directories_by_identity(true);

    // 3. Global (user) dreamer schedules — the baseline every project inherits.
    let global_schedules = crate::jsonc::read_dreamer_task_schedules(
        &crate::config::resolve_user_config_path(&crate::config::config_home()),
    );

    let projects = state_by_identity
        .into_iter()
        .map(|(identity, states)| {
            let row = identity_to_row.get(&identity);
            // Prefer the enumerated worktree; else the session.directory reverse
            // map (resolves dir:<hash>); keep only if it still exists on disk.
            let resolved_dir = row
                .map(|r| r.primary_path.clone())
                .filter(|p| !p.is_empty())
                .or_else(|| dir_by_identity.get(&identity).cloned())
                .filter(|p| std::path::Path::new(p).is_dir());
            let label = match row {
                Some(r) => r.display_name.clone(),
                // No enumerated row: name from the resolved directory's basename
                // (e.g. dir:c1a3… → "Work") so the user sees a real name, not a
                // hash. Fall back to a shortened identity only when unresolvable.
                None => match &resolved_dir {
                    Some(dir) => basename(dir),
                    None if identity.starts_with("git:") => {
                        format!("git:{}…", &identity[4..std::cmp::min(identity.len(), 14)])
                    }
                    None => identity.clone(),
                },
            };
            // A worktree is usable for config read/write only if it still exists.
            let worktree = resolved_dir.clone();
            let (config_path, has_project_config, project_schedules) = match &worktree {
                Some(wt) => {
                    let path = crate::config::resolve_project_config_path(wt);
                    let has = crate::jsonc::config_has_dreamer_block(&path);
                    let sched = if has {
                        crate::jsonc::read_dreamer_task_schedules(&path)
                    } else {
                        HashMap::new()
                    };
                    (Some(path.to_string_lossy().to_string()), has, sched)
                }
                None => (None, false, HashMap::new()),
            };

            // Effective schedule per canonical task: project override → global →
            // built-in default. Identical for every project that only inherits.
            let tasks = crate::config::CANONICAL_DREAM_TASKS
                .iter()
                .filter(|&&task| {
                    crate::jsonc::startup_smart_notes_enabled() || task != "evaluate-smart-notes"
                })
                .map(|&task| {
                    let effective = project_schedules
                        .get(task)
                        .or_else(|| global_schedules.get(task))
                        .cloned()
                        .unwrap_or_else(|| crate::config::default_task_schedule(task).to_string());
                    let state = states.get(task);
                    // Trust the stored next-due only when the snapshot still
                    // reflects the schedule we're displaying; otherwise it's a
                    // stale artifact of an old schedule → omit (no "next 5h ago").
                    let next_due_at = state.and_then(|s| {
                        if s.schedule.as_deref() == Some(effective.as_str()) {
                            s.next_due_at
                        } else {
                            None
                        }
                    });
                    DreamerProjectTask {
                        task: task.to_string(),
                        schedule: Some(effective),
                        last_run_at: state.and_then(|s| s.last_run_at),
                        next_due_at,
                        last_status: state.and_then(|s| s.last_status.clone()),
                        last_error: state.and_then(|s| s.last_error.clone()),
                        retry_count: state.map(|s| s.retry_count).unwrap_or(0),
                    }
                })
                .collect();

            DreamerProject {
                identity,
                label,
                worktree,
                config_path,
                has_project_config,
                tasks,
            }
        })
        .collect();

    Ok(projects)
}

pub fn get_dream_state(conn: &Connection) -> Result<Vec<DreamStateEntry>, rusqlite::Error> {
    // Degrade to empty on a pre-Dreamer-V2 DB (read-only dashboard, no migration).
    if !table_exists(conn, "dream_state") {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare("SELECT key, value FROM dream_state")?;
    let rows = stmt.query_map([], |row| {
        Ok(DreamStateEntry {
            key: row.get(0)?,
            value: row.get(1)?,
        })
    })?;
    rows.collect()
}

fn dream_run_select_columns(conn: &Connection) -> Option<String> {
    if !table_exists(conn, "dream_runs") {
        return None;
    }
    let memory_changes = if table_has_column(conn, "dream_runs", "memory_changes_json") {
        "memory_changes_json".to_string()
    } else {
        "NULL AS memory_changes_json".to_string()
    };
    let parent_session = if table_has_column(conn, "dream_runs", "parent_session_id") {
        "parent_session_id".to_string()
    } else {
        "NULL AS parent_session_id".to_string()
    };

    Some(format!(
        "id, project_path, started_at, finished_at, holder_id, tasks_json, \
         tasks_succeeded, tasks_failed, smart_notes_surfaced, smart_notes_pending, \
         {memory_changes}, {parent_session}"
    ))
}

fn parse_dream_run_json<T: serde::de::DeserializeOwned>(
    value: &str,
    column_index: usize,
) -> Result<T, rusqlite::Error> {
    serde_json::from_str(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column_index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn map_dream_run_row(row: &rusqlite::Row<'_>) -> Result<DreamRun, rusqlite::Error> {
    let tasks_json_str: String = row.get(5)?;
    let memory_changes_json_str: Option<String> = row.get(10)?;

    Ok(DreamRun {
        id: row.get(0)?,
        project_path: row.get(1)?,
        started_at: row.get(2)?,
        finished_at: row.get(3)?,
        holder_id: row.get(4)?,
        tasks_json: parse_dream_run_json(&tasks_json_str, 5)?,
        tasks_succeeded: row.get(6)?,
        tasks_failed: row.get(7)?,
        smart_notes_surfaced: row.get(8)?,
        smart_notes_pending: row.get(9)?,
        memory_changes_json: memory_changes_json_str
            .as_deref()
            .map(|value| parse_dream_run_json(value, 10))
            .transpose()?,
        parent_session_id: row.get(11)?,
    })
}

type TokenRow = (String, i64, i64, i64, i64, i64);

fn map_token_row(row: &rusqlite::Row<'_>) -> Result<TokenRow, rusqlite::Error> {
    Ok((
        row.get::<_, Option<String>>(0)?.unwrap_or_default(),
        row.get::<_, i64>(1)?,
        row.get::<_, i64>(2)?,
        row.get::<_, i64>(3)?,
        row.get::<_, i64>(4)?,
        row.get::<_, i64>(5)?,
    ))
}

fn enrich_dream_run_tokens(conn: &Connection, run: &mut DreamRun) {
    let Ok(mut tasks) = serde_json::from_value::<Vec<serde_json::Value>>(run.tasks_json.clone())
    else {
        return;
    };
    // Scope the token join to THIS run's parent (dreamer child) session when we
    // have it (Dreamer v2): per-project leases let the same task name run
    // concurrently across projects, so a pure time-window + task join would
    // cross-sum overlapping runs' tokens. Legacy rows (parent_session_id NULL)
    // fall back to the time-window join — still correct for them because v1 ran
    // one project at a time so windows never overlapped.
    let rows_result = if let Some(parent) = run.parent_session_id.as_deref() {
        let Ok(mut stmt) = conn.prepare(
            "SELECT task, COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens), 0),
                    COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0)
             FROM subagent_invocations
             WHERE subagent = 'dreamer' AND session_id = ?1
               AND started_at >= ?2 AND started_at <= ?3
             GROUP BY task",
        ) else {
            return;
        };
        stmt.query_map(
            rusqlite::params![parent, run.started_at, run.finished_at],
            map_token_row,
        )
        .map(|rows| rows.flatten().collect::<Vec<_>>())
    } else {
        let Ok(mut stmt) = conn.prepare(
            "SELECT task, COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens), 0),
                    COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0)
             FROM subagent_invocations
             WHERE subagent = 'dreamer' AND started_at >= ?1 AND started_at <= ?2
             GROUP BY task",
        ) else {
            return;
        };
        stmt.query_map(
            rusqlite::params![run.started_at, run.finished_at],
            map_token_row,
        )
        .map(|rows| rows.flatten().collect::<Vec<_>>())
    };
    let Ok(collected) = rows_result else {
        return;
    };
    let mut totals = std::collections::HashMap::new();
    for row in collected {
        totals.insert(row.0.clone(), row);
    }
    for task in &mut tasks {
        let Some(name) = task.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some((_, total, input, output, cache_read, cache_write)) = totals.get(name) {
            if let Some(obj) = task.as_object_mut() {
                obj.insert(
                    "tokens".to_string(),
                    serde_json::json!({
                        "total": total,
                        "input": input,
                        "output": output,
                        "cache_read": cache_read,
                        "cache_write": cache_write,
                    }),
                );
            }
        }
    }
    run.tasks_json = serde_json::Value::Array(tasks);
}

#[derive(Debug, Serialize, Clone)]
pub struct DreamMemoryChange {
    pub id: i64,
    pub category: String,
    pub content: String,
    pub status: String,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct DreamRunMemoryDetail {
    pub written: Vec<DreamMemoryChange>,
    pub archived: Vec<DreamMemoryChange>,
    pub merged: Vec<DreamMemoryChange>,
}

/// Fetch a set of memories by id and project them into DreamMemoryChange rows,
/// preserving the order of `ids` (a memory may have been deleted since the run,
/// in which case it is silently dropped).
fn fetch_dream_memory_changes(
    conn: &Connection,
    ids: &[i64],
) -> Result<Vec<DreamMemoryChange>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
    let sql =
        format!("SELECT id, category, content, status FROM memories WHERE id IN ({placeholders})");
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let params: Vec<&dyn rusqlite::ToSql> =
        ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
    let mut by_id: std::collections::HashMap<i64, DreamMemoryChange> =
        std::collections::HashMap::new();
    let mut rows = stmt.query(params.as_slice()).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let id: i64 = row.get(0).map_err(|e| e.to_string())?;
        by_id.insert(
            id,
            DreamMemoryChange {
                id,
                category: row.get(1).map_err(|e| e.to_string())?,
                content: row.get(2).map_err(|e| e.to_string())?,
                status: row.get(3).map_err(|e| e.to_string())?,
            },
        );
    }
    // Preserve input id order; skip ids no longer present.
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

/// Build the exact memory-change detail from a run's stored `memory_changes_json`
/// id arrays. Returns `None` when the blob is absent or carries no id arrays
/// (older runs that recorded counts only) so the caller falls back to the
/// time-window reconstruction.
fn exact_dream_run_memory_changes(
    conn: &Connection,
    memory_changes_json: Option<&str>,
) -> Result<Option<DreamRunMemoryDetail>, String> {
    let Some(raw) = memory_changes_json else {
        return Ok(None);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(None);
    };
    let ids = |key: &str| -> Vec<i64> {
        value
            .get(key)
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|n| n.as_i64()).collect())
            .unwrap_or_default()
    };
    let written_ids = ids("writtenIds");
    let archived_ids = ids("archivedIds");
    let merged_ids = ids("mergedIds");
    // No id arrays at all → counts-only legacy row; let the caller approximate.
    if value.get("writtenIds").is_none()
        && value.get("archivedIds").is_none()
        && value.get("mergedIds").is_none()
    {
        return Ok(None);
    }
    Ok(Some(DreamRunMemoryDetail {
        written: fetch_dream_memory_changes(conn, &written_ids)?,
        archived: fetch_dream_memory_changes(conn, &archived_ids)?,
        merged: fetch_dream_memory_changes(conn, &merged_ids)?,
    }))
}

/// Reconstruct WHICH memories a dream run changed, by time-window over the run's
/// [started_at, finished_at]. `dream_runs` stores only counts (id-set diffs at
/// run time), so this is the retroactive view for existing runs:
///   - written  = memories created in the window
///   - merged   = memories superseded (merged into a canonical) in the window
///   - archived = memories archived (non-merged) in the window that pre-existed
///
/// Exact for `written`; archived/merged can differ by edge cases from the stored
/// count (e.g. a memory archived then un-archived). A future schema that records
/// the actual changed ids at run time would make this exact (see note).
pub fn get_dream_run_memory_changes(
    conn: &Connection,
    run_id: i64,
) -> Result<DreamRunMemoryDetail, String> {
    if !table_exists(conn, "dream_runs") {
        return Ok(DreamRunMemoryDetail::default());
    }
    let memory_changes_col = if table_has_column(conn, "dream_runs", "memory_changes_json") {
        "memory_changes_json"
    } else {
        "NULL AS memory_changes_json"
    };
    let (project_path, started_at, finished_at, memory_changes_json): (
        String,
        i64,
        i64,
        Option<String>,
    ) = conn
        .query_row(
            &format!(
                "SELECT project_path, started_at, finished_at, {memory_changes_col} FROM dream_runs WHERE id = ?1"
            ),
            rusqlite::params![run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|e| e.to_string())?;

    let paths = resolve_paths_for_memory_filter(conn, &project_path).map_err(|e| e.to_string())?;
    if paths.is_empty() {
        return Ok(DreamRunMemoryDetail::default());
    }

    // Exact path (#221): runs written by Dreamer v2 store the actual changed ids
    // in `memory_changes_json` ({writtenIds, archivedIds, mergedIds}). When
    // present, fetch those memories by id directly — exact, immune to the
    // time-window approximation. Older runs (counts only) fall through to the
    // time-window reconstruction below.
    if let Some(detail) = exact_dream_run_memory_changes(conn, memory_changes_json.as_deref())? {
        return Ok(detail);
    }
    let placeholders = paths.iter().map(|_| "?").collect::<Vec<_>>().join(", ");

    // One query covers all three buckets; classify per row in Rust so the
    // window/path predicates are written once.
    let sql = format!(
        "SELECT id, category, content, status, created_at, updated_at, superseded_by_memory_id
           FROM memories
          WHERE project_path IN ({placeholders})
            AND (
                  (created_at >= ?{c1} AND created_at <= ?{c2})
               OR (updated_at >= ?{c1} AND updated_at <= ?{c2})
            )",
        c1 = paths.len() + 1,
        c2 = paths.len() + 2,
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let mut params: Vec<&dyn rusqlite::ToSql> =
        paths.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
    params.push(&started_at);
    params.push(&finished_at);

    let mut detail = DreamRunMemoryDetail::default();
    let mut rows = stmt.query(params.as_slice()).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let id: i64 = row.get(0).map_err(|e| e.to_string())?;
        let category: String = row.get(1).map_err(|e| e.to_string())?;
        let content: String = row.get(2).map_err(|e| e.to_string())?;
        let status: String = row.get(3).map_err(|e| e.to_string())?;
        let created_at: i64 = row.get(4).map_err(|e| e.to_string())?;
        let updated_at: i64 = row.get(5).map_err(|e| e.to_string())?;
        let superseded: Option<i64> = row.get(6).map_err(|e| e.to_string())?;
        let change = DreamMemoryChange {
            id,
            category,
            content,
            status,
        };
        let created_in_window = created_at >= started_at && created_at <= finished_at;
        let updated_in_window = updated_at >= started_at && updated_at <= finished_at;
        // Classify by FINAL status first so a memory created AND archived/merged
        // in the SAME run lands in the bucket matching the headline count. The
        // headline counts (runner.ts) are id-set diffs on the active set, so a
        // created-then-archived row is NOT net-"written" (it ended archived) and a
        // created-then-merged row is "merged" — checking created_in_window first
        // mislabeled both as written. Order: merged → archived → written.
        if superseded.is_some() && updated_in_window {
            detail.merged.push(change);
        } else if change.status == "archived" && updated_in_window {
            detail.archived.push(change);
        } else if created_in_window {
            detail.written.push(change);
        }
    }
    Ok(detail)
}

pub fn get_dream_runs(
    conn: &Connection,
    project_path: Option<&str>,
    limit: usize,
) -> Result<Vec<DreamRun>, String> {
    let Some(select_columns) = dream_run_select_columns(conn) else {
        return Ok(Vec::new());
    };
    let normalized_limit = std::cmp::max(limit, 1) as i64;
    let mut runs: Vec<DreamRun> = Vec::new();

    if let Some(project_path) = project_path {
        // Resolve identity-equivalent stored paths (git:/dir: forms, legacy raw
        // paths) so dream runs group the same way the Memories tab does — a
        // literal `WHERE project_path = ?` misses normalized-identity projects.
        let paths = resolve_paths_for_table_filter(conn, "dream_runs", project_path)
            .map_err(|e| e.to_string())?;
        let placeholders = build_in_placeholders(paths.len(), 1);
        let limit_idx = paths.len() + 1;
        let sql = format!(
            "SELECT {select_columns}
             FROM dream_runs
             WHERE project_path IN ({placeholders})
             ORDER BY finished_at DESC
             LIMIT ?{limit_idx}"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(paths.len() + 1);
        for p in &paths {
            params.push(p);
        }
        params.push(&normalized_limit);
        let mut rows = stmt.query(params.as_slice()).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let mapped = map_dream_run_row(row).map_err(|e| e.to_string())?;
            runs.push(mapped);
        }
    } else {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {select_columns}
                 FROM dream_runs
                 ORDER BY finished_at DESC
                 LIMIT ?1"
            ))
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(rusqlite::params![normalized_limit])
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let mapped = map_dream_run_row(row).map_err(|e| e.to_string())?;
            runs.push(mapped);
        }
    }

    for run in &mut runs {
        enrich_dream_run_tokens(conn, run);
    }
    Ok(runs)
}

// Dreamer v2 has no dashboard-writable queue: the per-task scheduler drains
// directly off task_schedule_state + keyed leases inside the running host, and
// the dashboard is DB-only (no live channel to trigger an in-process run).
// Manual runs go through `/ctx-dream` in the harness. The dashboard reflects
// schedule state read-only via get_task_schedule_state.

// ── User Memory types ───────────────────────────────────────

#[derive(Debug, Serialize, Clone)]
pub struct UserMemory {
    pub id: i64,
    pub content: String,
    pub status: String,
    pub promoted_at: Option<i64>,
    pub source_candidate_ids: Option<serde_json::Value>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Serialize, Clone)]
pub struct UserMemoryCandidate {
    pub id: i64,
    pub content: String,
    pub session_id: String,
    pub source_compartment_start: Option<i64>,
    pub source_compartment_end: Option<i64>,
    pub created_at: i64,
}

// ── User Memory queries ──────────────────────────────────────

pub fn get_user_memories(
    conn: &Connection,
    status_filter: Option<&str>,
) -> Result<Vec<UserMemory>, rusqlite::Error> {
    let mut conditions = Vec::new();
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if let Some(s) = status_filter {
        params.push(Box::new(s.to_string()));
        conditions.push(format!("status = ?{}", params.len()));
    }

    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    };

    let sql = format!(
        "SELECT id, content, status, promoted_at, source_candidate_ids, created_at, updated_at
         FROM user_memories
         {}
         ORDER BY created_at DESC",
        where_clause
    );

    let mut stmt = conn.prepare(&sql)?;
    let param_refs: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let rows = stmt.query_map(param_refs.as_slice(), |row| {
        let source_candidate_ids: Option<String> = row.get(4)?;
        Ok(UserMemory {
            id: row.get(0)?,
            content: row.get(1)?,
            status: row.get(2)?,
            promoted_at: row.get(3)?,
            source_candidate_ids: source_candidate_ids
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok()),
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
        })
    })?;
    rows.collect()
}

pub fn get_user_memory_candidates(
    conn: &Connection,
) -> Result<Vec<UserMemoryCandidate>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT id, content, session_id, source_compartment_start, source_compartment_end, created_at
         FROM user_memory_candidates
         ORDER BY created_at DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(UserMemoryCandidate {
            id: row.get(0)?,
            content: row.get(1)?,
            session_id: row.get(2)?,
            source_compartment_start: row.get(3)?,
            source_compartment_end: row.get(4)?,
            created_at: row.get(5)?,
        })
    })?;
    rows.collect()
}

pub fn dismiss_user_memory(conn: &mut Connection, id: i64) -> Result<(), rusqlite::Error> {
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    // A repeat dismiss must not rewrite the timestamp or tell sessions the profile changed.
    let affected = tx.execute(
        "UPDATE user_memories SET status = 'dismissed', updated_at = ?1 WHERE id = ?2 AND status = 'active'",
        params![now_millis(), id],
    )?;
    if affected > 0 {
        bump_project_user_profile_version(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

pub fn restore_user_memory(conn: &mut Connection, id: i64) -> Result<(), rusqlite::Error> {
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    let affected = tx.execute(
        "UPDATE user_memories SET status = 'active', updated_at = ?1 WHERE id = ?2 AND status = 'dismissed'",
        params![now_millis(), id],
    )?;
    // Same invariant as dismiss/delete: user_memories render into the cached
    // m[0] <user-profile> block, so a restore must bump the global
    // user-profile version or running sessions keep serving the profile
    // without the restored entry. The status predicate keeps affected at 0
    // for a row that is already active, so a no-op restore cannot
    // invalidate every running session's cached profile.
    if affected > 0 {
        bump_project_user_profile_version(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

pub fn delete_user_memory(conn: &mut Connection, id: i64) -> Result<(), rusqlite::Error> {
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    let affected = tx.execute("DELETE FROM user_memories WHERE id = ?1", params![id])?;
    if affected > 0 {
        bump_project_user_profile_version(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

pub fn update_user_memory_content(
    conn: &mut Connection,
    id: i64,
    content: &str,
) -> Result<(), rusqlite::Error> {
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;
    let affected = tx.execute(
        "UPDATE user_memories SET content = ?1, updated_at = ?2 WHERE id = ?3",
        params![content, now_millis(), id],
    )?;
    // user_memories render into the cached m[0] <user-profile> block, so an
    // edit must bump the global user-profile version or running sessions keep
    // serving stale content (same invariant dismiss/delete rely on).
    if affected > 0 {
        bump_project_user_profile_version(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

pub fn delete_user_memory_candidate(conn: &Connection, id: i64) -> Result<(), rusqlite::Error> {
    crate::writer_diagnostics::statement("delete_user_memory_candidate", || {
        conn.execute(
            "DELETE FROM user_memory_candidates WHERE id = ?1",
            params![id],
        )
    })?;
    Ok(())
}

pub fn promote_user_memory_candidate(
    conn: &mut Connection,
    id: i64,
) -> Result<(), rusqlite::Error> {
    let now = now_millis();
    let tx = crate::writer_diagnostics::begin(conn, concat!(file!(), ":", line!()))?;

    let content: String = tx.query_row(
        "SELECT content FROM user_memory_candidates WHERE id = ?1",
        params![id],
        |row| row.get(0),
    )?;

    tx.execute(
        "INSERT INTO user_memories
           (content, status, promoted_at, source_candidate_ids, created_at, updated_at)
         VALUES (?1, 'active', ?2, ?3, ?2, ?2)",
        params![content, now, format!("[{id}]")],
    )?;
    tx.execute(
        "DELETE FROM user_memory_candidates WHERE id = ?1",
        params![id],
    )?;
    bump_project_user_profile_version(&tx)?;

    tx.commit()?;
    Ok(())
}

// ── Database health ───────────────────────────────────────

pub fn get_db_health(db_path: &PathBuf) -> DbHealth {
    let exists = db_path.exists();
    let size_bytes: u64 = if exists {
        std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };

    let wal_path = db_path.with_extension("db-wal");
    let wal_size_bytes: u64 = if wal_path.exists() {
        std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };

    let mut table_counts = Vec::new();
    if exists {
        if let Ok(conn) = open_readonly(db_path) {
            let tables = [
                "memories",
                "compartments",
                "session_facts",
                "notes",
                "session_meta",
                "tags",
                "pending_ops",
                "task_schedule_state",
                "dream_state",
            ];
            for table in &tables {
                let count: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {}", table), [], |r| r.get(0))
                    .unwrap_or(0);
                table_counts.push(TableCount {
                    table_name: table.to_string(),
                    row_count: count,
                });
            }
        }
    }

    DbHealth {
        exists,
        path: db_path.to_string_lossy().to_string(),
        size_bytes,
        wal_size_bytes,
        table_counts,
    }
}

#[cfg(test)]
mod cache_session_list_query_tests {
    use super::*;

    fn cache_list_db() -> Connection {
        let conn = Connection::open_in_memory().expect("open cache-list DB");
        conn.execute_batch(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                title TEXT,
                time_updated INTEGER NOT NULL,
                time_archived INTEGER
            );
            CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            CREATE INDEX message_session_time ON message(session_id, time_created);",
        )
        .expect("create cache-list schema");
        conn
    }

    fn insert_session(conn: &Connection, id: &str, updated: i64) {
        conn.execute(
            "INSERT INTO session (id, title, time_updated, time_archived)
             VALUES (?1, NULL, ?2, NULL)",
            params![id, updated],
        )
        .expect("insert session");
    }

    fn insert_message(conn: &Connection, id: &str, session_id: &str, time: i64, total: i64) {
        let data = serde_json::json!({
            "role": if total > 0 { "assistant" } else { "tool" },
            "tokens": { "total": total }
        })
        .to_string();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, data)
             VALUES (?1, ?2, ?3, ?4)",
            params![id, session_id, time, data],
        )
        .expect("insert message");
    }

    #[test]
    fn opencode_list_query_reads_only_paged_session_metadata() {
        let sql = recent_opencode_cache_sessions_sql(
            OpenCodeStoreGeneration::V1,
            OpenCodeCacheActivity::SessionRow,
        )
        .to_ascii_lowercase();
        assert!(sql.contains("from session"));
        assert!(recent_opencode_cache_sessions_sql(
            OpenCodeStoreGeneration::V2,
            OpenCodeCacheActivity::SessionRow,
        )
        .to_ascii_lowercase()
        .contains("from session_v2"));
        assert!(sql.contains("time_archived is null"));
        assert!(sql.contains("order by time_updated desc"));
        assert!(sql.contains("limit ?1 offset ?2"));
        assert!(!sql.contains("message"));
        assert!(!sql.contains("json_extract"));
    }

    #[test]
    fn recent_event_fast_path_is_session_scoped_and_bounded() {
        let sql = RECENT_OPENCODE_SESSION_MESSAGES_SQL.to_ascii_lowercase();
        assert!(sql.contains("session_id = ?1"));
        assert!(sql.contains("order by time_created desc"));
        assert!(sql.contains("limit ?2"));
        assert!(!sql.contains("json_extract"));
    }

    #[test]
    fn first_event_probe_is_session_scoped_and_bounded() {
        let sql = FIRST_OPENCODE_CACHE_EVENT_SQL.to_ascii_lowercase();
        assert!(sql.contains("session_id = ?1"));
        assert!(sql.contains("order by time_created asc"));
        assert!(sql.contains("limit 1"));
        assert!(!sql.contains("group by"));
    }

    #[test]
    fn cache_event_older_than_two_hundred_newer_rows_still_qualifies() {
        let conn = cache_list_db();
        insert_session(&conn, "heavy", 1_000);
        insert_message(&conn, "event", "heavy", 1, 10);
        for time in 2..=202 {
            insert_message(&conn, &format!("raw-{time}"), "heavy", time, 0);
        }

        let sessions = load_recent_opencode_cache_sessions_from_conn(
            &conn,
            OpenCodeStoreGeneration::V1,
            1,
            &HashSet::new(),
        );

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "heavy");
    }

    #[test]
    fn candidate_paging_finds_event_session_after_first_batch() {
        let conn = cache_list_db();
        for index in 0..4 {
            let id = format!("eventless-{index}");
            insert_session(&conn, &id, 100 - index);
            insert_message(&conn, &format!("message-{index}"), &id, 1, 0);
        }
        insert_session(&conn, "older-event", 1);
        insert_message(&conn, "older-event-message", "older-event", 1, 10);

        let sessions = load_recent_opencode_cache_sessions_from_conn(
            &conn,
            OpenCodeStoreGeneration::V1,
            1,
            &HashSet::new(),
        );

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "older-event");
    }

    #[test]
    fn hidden_subagents_do_not_consume_the_return_limit() {
        let conn = cache_list_db();
        let mut hidden = HashSet::new();
        for index in 0..50 {
            let id = format!("subagent-{index:02}");
            insert_session(&conn, &id, 100 - index);
            insert_message(&conn, &format!("event-{index}"), &id, 1, 10);
            hidden.insert(id);
        }
        insert_session(&conn, "primary", 1);
        insert_message(&conn, "primary-event", "primary", 1, 10);

        let sessions = load_recent_opencode_cache_sessions_from_conn(
            &conn,
            OpenCodeStoreGeneration::V1,
            1,
            &hidden,
        );

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "primary");
    }

    /// The two tables the Cache tab list reads, exactly as a real OpenCode
    /// 2.0.15 host created them (read back from `sqlite_master` of a store the
    /// pinned CLI wrote), with the indexes it put on `session_message`.
    const OPENCODE2_0_15_SCHEMA: &str = "
        CREATE TABLE `session_v2` (
          `id` text PRIMARY KEY,
          `project_id` text NOT NULL,
          `workspace_id` text,
          `parent_id` text,
          `fork_session_id` text,
          `fork_boundary` text,
          `slug` text NOT NULL,
          `directory` text NOT NULL,
          `path` text,
          `title` text,
          `version` text NOT NULL,
          `share_url` text,
          `summary_additions` integer,
          `summary_deletions` integer,
          `summary_files` integer,
          `summary_diffs` text,
          `metadata` text,
          `cost` real DEFAULT 0 NOT NULL,
          `tokens_input` integer DEFAULT 0 NOT NULL,
          `tokens_output` integer DEFAULT 0 NOT NULL,
          `tokens_reasoning` integer DEFAULT 0 NOT NULL,
          `tokens_cache_read` integer DEFAULT 0 NOT NULL,
          `tokens_cache_write` integer DEFAULT 0 NOT NULL,
          `revert` text,
          `permission` text,
          `agent` text,
          `model` text,
          `time_created` integer NOT NULL,
          `time_updated` integer NOT NULL,
          `time_idle` integer,
          `time_viewed` integer,
          `idle_outcome` text,
          `time_compacting` integer,
          `time_archived` integer,
          `time_suspended` integer,
          `resume_attempts` integer DEFAULT 0 NOT NULL
        );
        CREATE TABLE `session_message` (
          `id` text PRIMARY KEY,
          `session_id` text NOT NULL,
          `type` text NOT NULL,
          `seq` integer NOT NULL,
          `time_created` integer NOT NULL,
          `time_updated` integer NOT NULL,
          `data` text NOT NULL,
          CONSTRAINT `fk_session_message_session_id_session_v2_id_fk` FOREIGN KEY (`session_id`) REFERENCES `session_v2`(`id`) ON DELETE CASCADE
        );
        CREATE UNIQUE INDEX `session_message_session_seq_idx` ON `session_message` (`session_id`,`seq`);
        CREATE INDEX `session_message_session_type_seq_idx` ON `session_message` (`session_id`,`type`,`seq`);
        CREATE INDEX `session_message_session_time_created_id_idx` ON `session_message` (`session_id`,`time_created`,`id`);
        CREATE INDEX `session_message_time_created_idx` ON `session_message` (`time_created`);
    ";

    fn opencode2_db() -> Connection {
        let conn = Connection::open_in_memory().expect("open OpenCode 2 DB");
        conn.execute_batch(OPENCODE2_0_15_SCHEMA)
            .expect("create OpenCode 2.0.15 schema");
        conn
    }

    fn insert_v2_session(conn: &Connection, id: &str, updated: i64) {
        conn.execute(
            "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
             VALUES (?1, 'project', ?1, '/work', '2.0.15', 1, ?2)",
            params![id, updated],
        )
        .expect("insert session_v2");
    }

    /// An assistant row whose tokens make it a cache event; `updated` is the
    /// row's `time_updated`, which the host rewrites as the step streams in.
    fn insert_v2_assistant(
        conn: &Connection,
        session_id: &str,
        seq: i64,
        created: i64,
        updated: i64,
    ) {
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
             VALUES (?1, ?2, 'assistant', ?3, ?4, ?5, ?6)",
            params![
                format!("{session_id}-{seq}"),
                session_id,
                seq,
                created,
                updated,
                serde_json::json!({ "tokens": { "input": 10, "output": 5 } }).to_string(),
            ],
        )
        .expect("insert session_message");
    }

    // Timeline observed on a real OpenCode 2.0.15 host during a multi-step
    // turn: session_v2.time_updated stayed at the prompt time while each
    // step's assistant row, the newest by seq, kept being rewritten.
    #[test]
    fn opencode2_list_dates_a_live_turn_by_its_newest_message_row() {
        let conn = opencode2_db();
        insert_v2_session(&conn, "live", 1_000);
        insert_v2_assistant(&conn, "live", 6, 1_100, 2_500);
        insert_v2_assistant(&conn, "live", 14, 2_600, 5_000);
        insert_v2_session(&conn, "idle", 3_000);
        insert_v2_assistant(&conn, "idle", 4, 2_900, 3_000);
        // No message yet: the session row's own time still dates it.
        insert_v2_session(&conn, "fresh", 4_000);

        assert_eq!(
            opencode_cache_activity(&conn, OpenCodeStoreGeneration::V2),
            OpenCodeCacheActivity::NewestMessage
        );
        assert_eq!(
            opencode_cache_activity_note(&conn, OpenCodeStoreGeneration::V2),
            None
        );

        let sessions = load_recent_opencode_cache_sessions_from_conn(
            &conn,
            OpenCodeStoreGeneration::V2,
            10,
            &HashSet::new(),
        );
        let listed: Vec<(&str, i64)> = sessions
            .iter()
            .map(|row| (row.session_id.as_str(), row.last_activity_ms))
            .collect();
        assert_eq!(listed, vec![("live", 5_000), ("idle", 3_000)]);
        assert!(sessions.iter().all(|row| row.harness == Harness::Opencode2));
    }

    // Every poll runs this query, so it must reach each session's newest row
    // through the (session_id, seq) index instead of reading every message.
    #[test]
    fn opencode2_list_query_seeks_the_session_seq_index() {
        let conn = opencode2_db();
        let sql = recent_opencode_cache_sessions_sql(
            OpenCodeStoreGeneration::V2,
            OpenCodeCacheActivity::NewestMessage,
        );
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("plan the OpenCode 2 list query");
        let plan: Vec<String> = stmt
            .query_map(params![10_i64, 0_i64], |row| row.get::<_, String>(3))
            .expect("read the plan")
            .flatten()
            .collect();
        let message_steps: Vec<&String> = plan
            .iter()
            .filter(|step| {
                step.contains(" m ") || step.ends_with(" m") || step.contains("session_message")
            })
            .collect();
        assert!(
            !message_steps.is_empty()
                && message_steps.iter().all(|step| {
                    step.starts_with("SEARCH") && step.contains("session_message_session_seq_idx")
                }),
            "session_message must only be reached by an index seek: {plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("GROUP BY")),
            "the list query must not group message rows: {plan:?}"
        );
    }

    // A store whose session_message has no time_updated column still lists
    // its sessions by the session row's time, and says why they stay still.
    #[test]
    fn opencode2_store_without_message_time_updated_lists_sessions_and_notes_it() {
        let conn = Connection::open_in_memory().expect("open OpenCode 2 DB");
        conn.execute_batch(
            "CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                title TEXT,
                time_updated INTEGER NOT NULL,
                time_archived INTEGER
            );
            CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            INSERT INTO session_v2 VALUES ('ses', NULL, 1000, NULL);
            INSERT INTO session_message VALUES ('m1', 'ses', 'assistant', 1, 900, '{\"tokens\":{}}');",
        )
        .expect("create OpenCode 2 store without message time_updated");

        assert_eq!(
            opencode_cache_activity(&conn, OpenCodeStoreGeneration::V2),
            OpenCodeCacheActivity::SessionRow
        );
        assert_eq!(
            opencode_cache_activity_note(&conn, OpenCodeStoreGeneration::V2),
            Some(OPENCODE2_ACTIVITY_FALLBACK_NOTE)
        );
        let sessions = load_recent_opencode_cache_sessions_from_conn(
            &conn,
            OpenCodeStoreGeneration::V2,
            10,
            &HashSet::new(),
        );
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "ses");
        assert_eq!(sessions[0].last_activity_ms, 1000);
    }

    // Measures the list query on a synthetic store with the real 2.0.15
    // schema. Run with:
    // cargo test --lib opencode2_list_query_benchmark -- --ignored --nocapture
    #[test]
    #[ignore]
    fn opencode2_list_query_benchmark() {
        for (sessions, per_session) in [(3_000_i64, 100_i64), (10_000, 100)] {
            let conn = opencode2_db();
            conn.execute_batch("BEGIN").unwrap();
            {
                let mut session = conn
                    .prepare(
                        "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
                         VALUES (?1, 'p', ?1, '/w', '2.0.15', 1, ?2)",
                    )
                    .unwrap();
                let mut message = conn
                    .prepare(
                        "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
                         VALUES (?1, ?2, 'assistant', ?3, ?4, ?4, '{\"tokens\":{}}')",
                    )
                    .unwrap();
                for s in 0..sessions {
                    let id = format!("ses-{s:06}");
                    session.execute(params![id, s * 1_000]).unwrap();
                    for seq in 0..per_session {
                        message
                            .execute(params![format!("{id}-{seq}"), id, seq, s * 1_000 + seq])
                            .unwrap();
                    }
                }
            }
            conn.execute_batch("COMMIT; ANALYZE;").unwrap();
            let sql = recent_opencode_cache_sessions_sql(
                OpenCodeStoreGeneration::V2,
                OpenCodeCacheActivity::NewestMessage,
            );
            let mut stmt = conn.prepare(&sql).unwrap();
            let runs = 20;
            let start = std::time::Instant::now();
            for _ in 0..runs {
                let rows: Vec<String> = stmt
                    .query_map(params![200_i64, 0_i64], |row| row.get(0))
                    .unwrap()
                    .flatten()
                    .collect();
                assert_eq!(rows.len(), 200);
            }
            let per_poll = start.elapsed().as_secs_f64() * 1_000.0 / f64::from(runs);
            println!(
                "{sessions} sessions, {} messages: {per_poll:.2} ms per list query",
                sessions * per_session
            );
        }
    }
}

#[cfg(test)]
mod opencode_parent_id_subagent_hide_tests {
    use super::*;
    use rusqlite::{params, Connection};
    use std::fs;

    fn insert_cache_message(conn: &Connection, id: &str, session_id: &str, time: i64) {
        let data = serde_json::json!({
            "role": "assistant",
            "tokens": { "input": 10, "cache": { "read": 80, "write": 10 }, "total": 100 }
        })
        .to_string();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
            params![id, session_id, time, data],
        )
        .unwrap();
    }

    #[test]
    fn hide_subagents_uses_opencode_parent_id_when_session_meta_is_missing() {
        let mut env = crate::test_env::EnvGuard::new();
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("mc");
        fs::create_dir_all(&storage).unwrap();
        let context_db = storage.join("context.db");
        Connection::open(&context_db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE session_meta (
                    session_id TEXT PRIMARY KEY,
                    harness TEXT NOT NULL DEFAULT 'opencode',
                    is_subagent INTEGER DEFAULT 0
                );",
            )
            .unwrap();

        let opencode_db = root.path().join("opencode.db");
        let oc = Connection::open(&opencode_db).unwrap();
        oc.execute_batch(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                title TEXT,
                time_updated INTEGER NOT NULL,
                time_archived INTEGER,
                parent_id TEXT
            );
            CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                data TEXT NOT NULL
            );",
        )
        .unwrap();
        oc.execute(
            "INSERT INTO session (id, title, time_updated, time_archived, parent_id)
             VALUES ('ses-primary', 'primary', 200, NULL, NULL)",
            [],
        )
        .unwrap();
        oc.execute(
            "INSERT INTO session (id, title, time_updated, time_archived, parent_id)
             VALUES ('ses-child', 'child', 300, NULL, 'ses-primary')",
            [],
        )
        .unwrap();
        insert_cache_message(&oc, "m-primary", "ses-primary", 200);
        insert_cache_message(&oc, "m-child", "ses-child", 300);

        env.set("MAGIC_CONTEXT_STORAGE_DIR", &storage);
        env.set("XDG_DATA_HOME", root.path());
        env.set("OPENCODE_DB", &opencode_db);
        assert!(resolve_db_path().unwrap().starts_with(root.path()));

        let stats = get_session_cache_stats_from_db(10, true, true, Some(Harness::Opencode));
        let ids: Vec<&str> = stats.iter().map(|row| row.session_id.as_str()).collect();
        assert!(
            ids.contains(&"ses-primary"),
            "primary session should remain visible: {ids:?}",
        );
        assert!(
            !ids.contains(&"ses-child"),
            "child with parent_id and no session_meta row must still be hidden: {ids:?}",
        );
    }

    // The Cache tab's "OpenCode 2" filter must list an OpenCode 2 store's
    // sessions, and the "OpenCode" filter must not list them.
    #[test]
    fn opencode2_harness_filter_lists_opencode2_store_sessions() {
        let mut env = crate::test_env::EnvGuard::new();
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("mc");
        fs::create_dir_all(&storage).unwrap();
        Connection::open(storage.join("context.db"))
            .unwrap()
            .execute_batch(
                "CREATE TABLE session_meta (
                    session_id TEXT PRIMARY KEY,
                    harness TEXT NOT NULL DEFAULT 'opencode',
                    is_subagent INTEGER DEFAULT 0
                );",
            )
            .unwrap();
        let opencode_db = root.path().join("opencode.db");
        let oc = Connection::open(&opencode_db).unwrap();
        oc.execute_batch(
            "CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                title TEXT,
                parent_id TEXT,
                time_updated INTEGER NOT NULL,
                time_archived INTEGER
            );
            CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message (session_id, seq);
            INSERT INTO session_v2 VALUES ('ses-v2', 'v2 session', NULL, 100, NULL);
            INSERT INTO session_message VALUES
                ('m1', 'ses-v2', 'assistant', 1, 110, 400, '{\"tokens\":{\"input\":10}}');",
        )
        .unwrap();

        env.set("MAGIC_CONTEXT_STORAGE_DIR", &storage);
        env.set("XDG_DATA_HOME", root.path());
        env.set("OPENCODE_DB", &opencode_db);

        let stats = get_session_cache_stats_from_db(10, true, false, Some(Harness::Opencode2));
        let listed: Vec<(Harness, &str, i64)> = stats
            .iter()
            .map(|row| (row.harness, row.session_id.as_str(), row.last_activity_ms))
            .collect();
        assert_eq!(listed, vec![(Harness::Opencode2, "ses-v2", 400)]);
        assert_eq!(stats[0].activity_note, None);

        let v1_only = get_session_cache_stats_from_db(10, true, false, Some(Harness::Opencode));
        assert!(
            v1_only.iter().all(|row| row.harness != Harness::Opencode2),
            "the OpenCode filter must not list OpenCode 2 sessions: {v1_only:?}"
        );
    }
}

#[cfg(test)]
mod session_history_slice_tests {
    use super::{extract_new_compartments_slice, extract_session_history_slice};

    #[test]
    fn extracts_inclusive_block() {
        let m0 = "<project-docs>x</project-docs>\n<session-history>\n## 1-2 · Example\nhi\n</session-history>\n<user-profile>y</user-profile>";
        let slice = extract_session_history_slice(m0).expect("slice present");
        assert!(slice.starts_with("<session-history>"));
        assert!(slice.ends_with("</session-history>"));
        assert!(slice.contains("## 1-2 · Example\nhi"));
        // Must NOT bleed into neighboring blocks.
        assert!(!slice.contains("project-docs"));
        assert!(!slice.contains("user-profile"));
    }

    #[test]
    fn m1_compartments_are_counted_when_m0_history_is_empty() {
        let m0 = "<session-history>\n</session-history>";
        let m1 = "<session-history-since>\n<new-compartments>\n## 11-14 · Continued\nnew material\n</new-compartments>\n</session-history-since>";
        let m0_chars = extract_session_history_slice(m0).unwrap().len() as i64;
        let m1_chars = extract_new_compartments_slice(m1).unwrap().len() as i64;

        // Through the real breakdown: a session whose m[0] was built before any
        // compartment existed serves every compartment from m[1], and the bucket
        // must count them there (issue 515's miscount showed a constant ~9 tokens).
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session_meta (session_id TEXT, last_input_tokens INTEGER,
                 system_prompt_tokens INTEGER, cached_m0_bytes BLOB, cached_m1_bytes BLOB,
                 memory_block_cache TEXT, memory_block_count INTEGER);
             CREATE TABLE compartments (session_id TEXT, title TEXT, content TEXT);
             CREATE TABLE session_facts (session_id TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_meta VALUES ('s', 50000, 1000, ?1, ?2, NULL, 0)",
            rusqlite::params![m0.as_bytes(), m1.as_bytes()],
        )
        .unwrap();
        let breakdown = super::get_context_token_breakdown(&conn, "s")
            .unwrap()
            .expect("breakdown for a session with recorded input");
        assert_eq!(
            breakdown.compartment_tokens,
            super::estimate_tokens(m0_chars) + super::estimate_tokens(m1_chars)
        );
        assert!(breakdown.compartment_tokens > super::estimate_tokens(m0_chars));
    }

    #[test]
    fn returns_none_when_absent() {
        // Pre-materialization snapshot or a snapshot without compartments.
        assert!(extract_session_history_slice("<project-docs>only</project-docs>").is_none());
        assert!(extract_session_history_slice("").is_none());
    }

    #[test]
    fn returns_none_on_unclosed_block() {
        // Defensive: an open tag with no close must not panic or over-read.
        assert!(extract_session_history_slice("<session-history>oops no close").is_none());
    }
}

#[cfg(test)]
mod representative_dir_tests {
    use super::dir_is_better_representative;
    use std::fs;

    #[test]
    fn main_checkout_beats_worktree_regardless_of_path_length() {
        let tmp = std::env::temp_dir().join(format!("mc-repr-{}", std::process::id()));
        let main = tmp.join("aft");
        // A worktree path is LONGER than the main checkout here, AND we also test
        // the reverse so length never overrides the main-vs-worktree preference.
        let worktree = tmp.join("alfonso/worktrees/abc/bg_00000004");
        fs::create_dir_all(main.join(".git")).unwrap(); // main: .git is a DIR
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join(".git"), "gitdir: /somewhere\n").unwrap(); // worktree: .git is a FILE

        let main_s = main.to_string_lossy().to_string();
        let wt_s = worktree.to_string_lossy().to_string();

        // The main checkout should win as the representative, even though some
        // worktree paths could be shorter in other layouts.
        assert!(dir_is_better_representative(&main_s, &wt_s));
        assert!(!dir_is_better_representative(&wt_s, &main_s));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn within_same_kind_shorter_path_wins() {
        // Two non-main dirs (neither has a .git): the shorter (closer to root) wins.
        assert!(dir_is_better_representative("/a/repo", "/a/repo/subdir"));
        assert!(!dir_is_better_representative("/a/repo/subdir", "/a/repo"));
    }
}

#[cfg(test)]
mod antigravity_harness_tests {
    use super::*;
    use rusqlite::Connection;
    use std::fs;

    #[test]
    fn parses_antigravity_harness_aliases_and_reports_state() {
        assert_eq!(
            "antigravity".parse::<Harness>().expect("antigravity"),
            Harness::Antigravity
        );
        assert_eq!("agy".parse::<Harness>().expect("agy"), Harness::Antigravity);
        assert_eq!(Harness::Antigravity.as_str(), "antigravity");
        assert!(Harness::Antigravity.has_magic_context_plugin_state());
        assert!(!Harness::Antigravity.mc_state_lives_in_store());
        assert_eq!(
            serde_json::to_string(&Harness::Antigravity).expect("serialize"),
            "\"antigravity\""
        );
    }

    #[test]
    fn lists_antigravity_sessions_and_services_messages_detail_and_cache_events() {
        let mut env = crate::test_env::EnvGuard::new();
        let data_home = tempfile::tempdir().expect("data home");
        let brain_root = tempfile::tempdir().expect("brain root");
        env.set("XDG_DATA_HOME", data_home.path());
        env.remove("MAGIC_CONTEXT_STORAGE_DIR");
        env.remove("OPENCODE_DB");
        crate::antigravity_sessions::clear_caches_for_tests();
        crate::antigravity_sessions::set_test_root_for_tests(brain_root.path().to_path_buf());

        let db_path = data_home
            .path()
            .join("cortexkit")
            .join("magic-context")
            .join("context.db");
        fs::create_dir_all(db_path.parent().expect("db parent")).expect("create db dir");
        let conn = Connection::open(&db_path).expect("open context db");
        conn.execute_batch(
            "CREATE TABLE session_projects (
                session_id TEXT NOT NULL,
                harness TEXT NOT NULL,
                project_path TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (session_id, harness)
            );
            INSERT INTO session_projects (session_id, harness, project_path, updated_at)
            VALUES ('conv-1', 'antigravity', 'git:agy-project', 1000);",
        )
        .expect("seed session_projects");

        let transcript_dir = brain_root
            .path()
            .join("conv-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&transcript_dir).expect("transcript dir");
        fs::write(
            transcript_dir.join("transcript.jsonl"),
            [
                r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-01-01T00:00:00.000Z","content":"<USER_REQUEST>Hello Antigravity</USER_REQUEST>"}"#,
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-01-01T00:00:05.000Z","model":"gemini-4-carbon-low","response":"Hello back.","input_tokens":100,"cache_read_tokens":25,"output_tokens":12}"#,
            ]
            .join("\n"),
        )
        .expect("write transcript");

        let rows = list_all_sessions(SessionFilter {
            harness: Some(Harness::Antigravity),
            ..SessionFilter::default()
        });
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].harness, Harness::Antigravity);
        assert_eq!(rows[0].session_id, "conv-1");
        assert_eq!(rows[0].title, "Hello Antigravity");
        assert_eq!(rows[0].project_identity, "git:agy-project");

        let messages = get_session_messages(Harness::Antigravity, "conv-1").expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[1].text_preview, "Hello back.");

        let detail =
            get_session_detail(None, Harness::Antigravity, "conv-1").expect("detail result");
        let detail = detail.expect("detail present");
        assert_eq!(detail.harness, Harness::Antigravity);
        assert_eq!(detail.messages_count, 2);
        assert_eq!(detail.cache_events_count, 1);
        assert_eq!(detail.project_identity, "git:agy-project");

        let events = get_session_cache_events(Harness::Antigravity, "conv-1", Some(10), None);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].harness, Harness::Antigravity);
        assert_eq!(events[0].input_tokens, 100);
        assert_eq!(events[0].cache_read, 25);
        assert_eq!(events[0].total_tokens, 137);
        assert_eq!(events[0].model.as_deref(), Some("gemini-4-carbon-low"));

        let stats = get_session_cache_stats_from_db(10, false, false, Some(Harness::Antigravity));
        assert!(stats.iter().any(|row| {
            row.harness == Harness::Antigravity
                && row.session_id == "conv-1"
                && row.managed
                && row.title.as_deref() == Some("Hello Antigravity")
        }));

        drop(conn);
        crate::antigravity_sessions::clear_caches_for_tests();
    }
}

#[cfg(test)]
mod session_identity_map_tests {
    use super::*;
    use rusqlite::Connection;
    use std::path::{Path, PathBuf};

    fn context_db_path(data_home: &Path) -> PathBuf {
        data_home
            .join("cortexkit")
            .join("magic-context")
            .join("context.db")
    }

    fn opencode_db_path(data_home: &Path) -> PathBuf {
        data_home.join("opencode").join("opencode.db")
    }

    fn with_temp_data_home<T>(run: impl FnOnce(&Path) -> T) -> T {
        let mut env = crate::test_env::EnvGuard::new();
        let data_home = tempfile::tempdir().expect("data home");
        let pi_root = tempfile::tempdir().expect("pi root");
        env.set("XDG_DATA_HOME", data_home.path());
        env.remove("MAGIC_CONTEXT_STORAGE_DIR");
        env.remove("OPENCODE_DB");
        env.remove("OPENCODE_CHANNEL");
        env.remove("OPENCODE_DISABLE_CHANNEL_DB");
        assert_eq!(super::data_home(), data_home.path());
        assert!(resolve_db_path().is_none_or(|path| path.starts_with(data_home.path())));
        crate::pi_sessions::clear_caches_for_tests();
        crate::pi_sessions::set_test_root_for_tests(pi_root.path().to_path_buf());

        let result = run(data_home.path());

        crate::pi_sessions::clear_caches_for_tests();
        result
    }

    fn create_context_db(data_home: &Path, with_session_projects: bool) -> Connection {
        let path = context_db_path(data_home);
        std::fs::create_dir_all(path.parent().expect("context parent")).expect("context dirs");
        let conn = Connection::open(&path).expect("open context db");
        conn.execute_batch(
            "CREATE TABLE memories (
                project_path TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active'
            );",
        )
        .expect("create memories");
        if with_session_projects {
            conn.execute_batch(
                "CREATE TABLE session_projects (
                    session_id TEXT NOT NULL,
                    harness TEXT NOT NULL,
                    project_path TEXT NOT NULL,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (session_id, harness)
                );",
            )
            .expect("create session_projects");
        }
        conn
    }

    fn create_opencode_db(data_home: &Path) -> Connection {
        let path = opencode_db_path(data_home);
        std::fs::create_dir_all(path.parent().expect("opencode parent")).expect("opencode dirs");
        let conn = Connection::open(&path).expect("open opencode db");
        conn.execute_batch(
            "CREATE TABLE project (
                id TEXT PRIMARY KEY,
                name TEXT,
                worktree TEXT NOT NULL
            );
            CREATE TABLE session (
                id TEXT PRIMARY KEY,
                title TEXT,
                project_id TEXT,
                directory TEXT,
                time_updated INTEGER NOT NULL,
                time_archived INTEGER
            );",
        )
        .expect("create opencode schema");
        conn
    }

    /// Tables of a fresh OpenCode 2 store as far as the dashboard reads them:
    /// sessions live in `session_v2`, and there is no `session`, `message` or
    /// `part` table (captured from a real OpenCode 2.0.18 host).
    fn create_opencode2_db(data_home: &Path) -> Connection {
        let path = opencode_db_path(data_home);
        std::fs::create_dir_all(path.parent().expect("opencode parent")).expect("opencode dirs");
        let conn = Connection::open(&path).expect("open opencode db");
        conn.execute_batch(
            "CREATE TABLE project (
                id TEXT PRIMARY KEY,
                name TEXT,
                worktree TEXT NOT NULL
            );
            CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                title TEXT,
                project_id TEXT,
                parent_id TEXT,
                directory TEXT NOT NULL,
                time_updated INTEGER NOT NULL,
                time_archived INTEGER
            );
            CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                data TEXT NOT NULL
            );",
        )
        .expect("create opencode 2 schema");
        conn
    }

    fn insert_session_project(conn: &Connection, session_id: &str, harness: &str, identity: &str) {
        conn.execute(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
             VALUES (?1, ?2, ?3, 1000)",
            (session_id, harness, identity),
        )
        .expect("insert session project");
    }

    #[test]
    fn load_session_identity_map_reads_known_harnesses_and_skips_unknown() {
        with_temp_data_home(|data_home| {
            let conn = create_context_db(data_home, true);
            insert_session_project(&conn, "oc-1", "opencode", "git:oc-root");
            insert_session_project(&conn, "pi-1", "pi", "dir:pi-root");
            insert_session_project(&conn, "omp-1", "omp", "dir:omp-root");
            insert_session_project(&conn, "weird-1", "future", "git:future-root");
            drop(conn);

            let map = load_session_identity_map();
            assert_eq!(
                map.get(&(Harness::Opencode, "oc-1".to_string())),
                Some(&"git:oc-root".to_string())
            );
            assert_eq!(
                map.get(&(Harness::Pi, "pi-1".to_string())),
                Some(&"dir:pi-root".to_string())
            );
            assert_eq!(
                map.get(&(Harness::Omp, "omp-1".to_string())),
                Some(&"dir:omp-root".to_string())
            );
            assert_eq!(map.len(), 3, "unknown harness rows must be skipped");
        });
    }

    #[test]
    fn load_session_identity_map_missing_table_returns_empty() {
        with_temp_data_home(|data_home| {
            let conn = create_context_db(data_home, false);
            drop(conn);

            assert!(load_session_identity_map().is_empty());
        });
    }

    #[test]
    fn list_opencode_sessions_uses_recorded_identities_and_leaves_unmapped_empty() {
        with_temp_data_home(|data_home| {
            let context = create_context_db(data_home, true);
            insert_session_project(&context, "mapped", "opencode", "git:mapped-root");
            drop(context);

            let oc = create_opencode_db(data_home);
            oc.execute(
                "INSERT INTO project (id, name, worktree) VALUES ('p1', 'Project One', '/slow/share')",
                [],
            )
            .expect("insert project");
            oc.execute(
                "INSERT INTO session (id, title, project_id, directory, time_updated, time_archived)
                 VALUES ('mapped', 'Mapped session', 'p1', '/slow/share', 200, NULL)",
                [],
            )
            .expect("insert mapped session");
            oc.execute(
                "INSERT INTO session (id, title, project_id, directory, time_updated, time_archived)
                 VALUES ('unmapped', 'Old session', 'p1', '/other/share', 100, NULL)",
                [],
            )
            .expect("insert unmapped session");
            drop(oc);

            let rows = list_opencode_sessions(&SessionFilter::default());
            let mapped = rows
                .iter()
                .find(|row| row.session_id == "mapped")
                .expect("mapped row");
            assert_eq!(mapped.project_identity, "git:mapped-root");
            let unmapped = rows
                .iter()
                .find(|row| row.session_id == "unmapped")
                .expect("unmapped row");
            assert_eq!(unmapped.project_identity, "");
        });
    }

    #[test]
    fn omp_session_display_falls_back_to_exact_pi_identity_without_prefix_matching() {
        with_temp_data_home(|data_home| {
            const MATCHED_ID: &str = "123e4567-e89b-12d3-a456-426614174000";
            const UNMATCHED_ID: &str = "123e4567-e89b-12d3-a456-426614174001";
            const PROJECT_IDENTITY: &str = "git:omp-project";

            let context = create_context_db(data_home, true);
            insert_session_project(&context, MATCHED_ID, "pi", PROJECT_IDENTITY);
            insert_session_project(&context, "123e4567", "pi", PROJECT_IDENTITY);
            drop(context);

            let omp_root = tempfile::tempdir().expect("OMP sessions");
            let project_dir = omp_root.path().join("omp-project");
            std::fs::create_dir_all(&project_dir).expect("OMP project session dir");
            for (session_id, file_name) in [
                (MATCHED_ID, "matched.jsonl"),
                (UNMATCHED_ID, "prefix-only.jsonl"),
            ] {
                std::fs::write(
                    project_dir.join(file_name),
                    format!(
                        "{{\"type\":\"session\",\"version\":3,\"id\":\"{session_id}\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/tmp/omp-project\"}}\n{{\"type\":\"message\",\"id\":\"u1\",\"parentId\":null,\"timestamp\":\"2026-01-01T00:00:01.000Z\",\"message\":{{\"role\":\"user\",\"content\":\"hello from OMP\"}}}}\n"
                    ),
                )
                .expect("write OMP session");
            }

            let sessions = crate::pi_sessions::scan_pi_session_dir_at(omp_root.path());
            assert_eq!(sessions.len(), 2, "the OMP fixture must be scanned");
            let rows = list_pi_compatible_sessions(
                &SessionFilter {
                    project_identity: Some(PROJECT_IDENTITY.to_string()),
                    ..SessionFilter::default()
                },
                Harness::Omp,
                sessions,
            );

            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].harness, Harness::Omp);
            assert_eq!(rows[0].session_id, MATCHED_ID);
            assert_eq!(rows[0].project_identity, PROJECT_IDENTITY);
        });
    }

    #[test]
    fn get_project_cards_groups_mapped_sessions_and_uses_main_checkout_representative() {
        with_temp_data_home(|data_home| {
            let temp = tempfile::tempdir().expect("projects");
            let main = temp.path().join("main-checkout");
            let worktree = temp.path().join("worktrees").join("bg_123");
            let unmapped = temp.path().join("unmapped");
            std::fs::create_dir_all(main.join(".git")).expect("main git dir");
            std::fs::create_dir_all(&worktree).expect("worktree dir");
            std::fs::write(
                worktree.join(".git"),
                "gitdir: ../main/.git/worktrees/bg_123\n",
            )
            .expect("worktree git file");
            std::fs::create_dir_all(&unmapped).expect("unmapped dir");

            let context = create_context_db(data_home, true);
            insert_session_project(&context, "main-session", "opencode", "git:shared-root");
            insert_session_project(&context, "worktree-session", "opencode", "git:shared-root");
            context
                .execute(
                    "INSERT INTO memories (project_path, status) VALUES ('git:shared-root', 'active')",
                    [],
                )
                .expect("insert memory");

            let oc = create_opencode_db(data_home);
            oc.execute(
                "INSERT INTO project (id, name, worktree) VALUES ('main', 'Main Project', ?1)",
                [main.to_string_lossy().as_ref()],
            )
            .expect("insert main project");
            oc.execute(
                "INSERT INTO project (id, name, worktree) VALUES ('worktree', 'Worktree Project', ?1)",
                [worktree.to_string_lossy().as_ref()],
            )
            .expect("insert worktree project");
            oc.execute(
                "INSERT INTO project (id, name, worktree) VALUES ('unmapped', 'Unmapped Project', ?1)",
                [unmapped.to_string_lossy().as_ref()],
            )
            .expect("insert unmapped project");
            oc.execute(
                "INSERT INTO session (id, title, project_id, directory, time_updated, time_archived)
                 VALUES ('main-session', 'Main', 'main', ?1, 100, NULL)",
                [main.to_string_lossy().as_ref()],
            )
            .expect("insert main session");
            oc.execute(
                "INSERT INTO session (id, title, project_id, directory, time_updated, time_archived)
                 VALUES ('worktree-session', 'Worktree', 'worktree', ?1, 200, NULL)",
                [worktree.to_string_lossy().as_ref()],
            )
            .expect("insert worktree session");
            oc.execute(
                "INSERT INTO session (id, title, project_id, directory, time_updated, time_archived)
                 VALUES ('unmapped-session', 'Unmapped', 'unmapped', ?1, 300, NULL)",
                [unmapped.to_string_lossy().as_ref()],
            )
            .expect("insert unmapped session");
            drop(oc);

            let cards = get_project_cards(&context);
            assert_eq!(
                cards.len(),
                1,
                "unmapped sessions should not form project cards"
            );
            let card = &cards[0];
            assert_eq!(card.identity, "git:shared-root");
            assert_eq!(card.session_count, 2);
            assert_eq!(card.primary_path, main.to_string_lossy().to_string());
            assert_eq!(card.display_name, "main-checkout");
            assert_eq!(card.memory_count, 1);
        });
    }

    #[test]
    fn get_project_cards_lists_opencode2_sessions_from_session_v2_with_their_directory() {
        with_temp_data_home(|data_home| {
            let temp = tempfile::tempdir().expect("projects");
            let project = temp.path().join("global");
            std::fs::create_dir_all(&project).expect("project dir");
            let project_path = project.to_string_lossy().to_string();

            let context = create_context_db(data_home, true);
            insert_session_project(&context, "ses_v2", "opencode2", "dir:6fb76e42d6dd");
            context
                .execute(
                    "INSERT INTO memories (project_path, status) VALUES ('dir:6fb76e42d6dd', 'active')",
                    [],
                )
                .expect("insert memory");

            let oc = create_opencode2_db(data_home);
            oc.execute(
                "INSERT INTO project (id, name, worktree) VALUES ('p1', NULL, ?1)",
                [project_path.as_str()],
            )
            .expect("insert project");
            oc.execute(
                "INSERT INTO session_v2 (id, title, project_id, directory, time_updated, time_archived)
                 VALUES ('ses_v2', 'Live session', 'p1', ?1, 500, NULL)",
                [project_path.as_str()],
            )
            .expect("insert v2 session");
            drop(oc);

            let sessions = list_opencode_sessions(&SessionFilter::default());
            assert_eq!(sessions.len(), 1, "the OpenCode 2 session must be listed");
            assert_eq!(sessions[0].harness, Harness::Opencode2);
            assert_eq!(sessions[0].project_identity, "dir:6fb76e42d6dd");

            let cards = get_project_cards(&context);
            assert_eq!(cards.len(), 1, "the OpenCode 2 project must get a card");
            let card = &cards[0];
            assert_eq!(card.identity, "dir:6fb76e42d6dd");
            assert_eq!(card.primary_path, project_path);
            assert_eq!(card.display_name, "global");
            assert_eq!(card.harnesses, vec![Harness::Opencode2]);
            assert_eq!(card.session_count, 1);
            assert_eq!(card.memory_count, 1);
        });
    }

    fn assert_project_cards_ignore_archives(generation: OpenCodeStoreGeneration) {
        with_temp_data_home(|data_home| {
            let archived_only = data_home.join("archived-only");
            let archived_checkout = data_home.join("main");
            let live_worktree = data_home.join("live-worktree");
            std::fs::create_dir(&archived_only).expect("archived-only project directory");
            std::fs::create_dir_all(archived_checkout.join(".git")).expect("main checkout");
            std::fs::create_dir(&live_worktree).expect("live worktree");
            std::fs::write(
                live_worktree.join(".git"),
                "gitdir: ../main/.git/worktrees/live\n",
            )
            .expect("worktree git file");

            let context = create_context_db(data_home, true);
            let (oc, harness) = match generation {
                OpenCodeStoreGeneration::V1 => (create_opencode_db(data_home), "opencode"),
                OpenCodeStoreGeneration::V2 => (create_opencode2_db(data_home), "opencode2"),
            };
            let sql = format!(
                "INSERT INTO {} (id, directory, time_updated, time_archived)
                 VALUES (?1, ?2, ?3, ?4)",
                opencode_session_table(generation)
            );
            for (id, dir, identity, updated, archived) in [
                (
                    "archived-only",
                    &archived_only,
                    "dir:archived-only",
                    300,
                    Some(400),
                ),
                (
                    "archived-main",
                    &archived_checkout,
                    "git:mixed",
                    200,
                    Some(400),
                ),
                ("live-worktree", &live_worktree, "git:mixed", 100, None),
            ] {
                insert_session_project(&context, id, harness, identity);
                oc.execute(
                    &sql,
                    (id, dir.to_str().expect("UTF-8 path"), updated, archived),
                )
                .expect("insert session");
            }
            context
                .execute(
                    "INSERT INTO memories (project_path) VALUES ('dir:archived-only')",
                    [],
                )
                .expect("insert archived project's memory");
            drop(oc);

            let cards = get_project_cards(&context);
            assert_eq!(cards.len(), 1, "only the mixed project should have a card");
            assert_eq!(cards[0].identity, "git:mixed");
            assert_eq!(cards[0].session_count, 1);
            assert_eq!(cards[0].last_activity_ms, 100);
            assert_eq!(cards[0].memory_count, 0);

            // A missing representative directory can hide a card with no memories.
            std::fs::remove_dir_all(&archived_checkout).expect("remove archived checkout");
            let cards_after_removal = get_project_cards(&context);
            let expected = Some(("live-worktree", live_worktree.to_str().unwrap()));
            assert_eq!(
                (
                    cards.first().map(|card| (card.display_name.as_str(), card.primary_path.as_str())),
                    cards_after_removal.first().map(|card| (card.display_name.as_str(), card.primary_path.as_str())),
                ),
                (expected, expected),
                "the live worktree should represent the card before and after the archived checkout disappears"
            );
        });
    }

    #[test]
    fn get_project_cards_ignore_archived_opencode1_sessions() {
        assert_project_cards_ignore_archives(OpenCodeStoreGeneration::V1);
    }

    #[test]
    fn get_project_cards_ignore_archived_opencode2_sessions() {
        assert_project_cards_ignore_archives(OpenCodeStoreGeneration::V2);
    }

    #[test]
    fn get_project_cards_flags_the_home_directory_identity_without_a_matching_path() {
        with_temp_data_home(|data_home| {
            // A card's identity and its resolved directory can disagree: identities
            // are hashed from a canonicalized home at session time, while the
            // representative directory may be empty or point elsewhere. The home
            // flag must follow the identity too, not just the path.
            let home = dirs::home_dir().expect("home dir");
            let canonical_home = std::fs::canonicalize(&home).expect("canonical home");
            let digest = md5::compute(canonical_home.to_string_lossy().as_bytes());
            let home_identity = format!("dir:{}", &format!("{digest:x}")[..12]);

            let temp = tempfile::tempdir().expect("projects");
            let elsewhere = temp.path().join("elsewhere");
            std::fs::create_dir_all(&elsewhere).expect("elsewhere dir");
            let elsewhere_path = elsewhere.to_string_lossy().to_string();

            let context = create_context_db(data_home, true);
            insert_session_project(&context, "home-session", "opencode2", &home_identity);
            insert_session_project(&context, "other-session", "opencode2", "dir:deadbeef0000");
            context
                .execute(
                    "INSERT INTO memories (project_path, status) VALUES (?1, 'active')",
                    [&home_identity],
                )
                .expect("insert memory");
            context
                .execute(
                    "INSERT INTO memories (project_path, status) VALUES ('dir:deadbeef0000', 'active')",
                    [],
                )
                .expect("insert memory");

            let oc = create_opencode2_db(data_home);
            oc.execute(
                "INSERT INTO project (id, name, worktree) VALUES ('p_elsewhere', NULL, ?1)",
                [elsewhere_path.as_str()],
            )
            .expect("insert project");
            for (session, updated) in [("home-session", 100), ("other-session", 200)] {
                oc.execute(
                    "INSERT INTO session_v2
                     (id, title, project_id, directory, time_updated, time_archived)
                     VALUES (?1, ?1, 'p_elsewhere', ?2, ?3, NULL)",
                    (session, elsewhere_path.as_str(), updated),
                )
                .expect("insert session");
            }
            drop(oc);

            let cards = get_project_cards(&context);
            let home_card = cards
                .iter()
                .find(|card| card.identity == home_identity)
                .expect("home card");
            assert!(
                home_card.is_home_project,
                "a card carrying home's identity is the home project even when its path is elsewhere"
            );
            assert_eq!(home_card.primary_path, elsewhere_path);

            let other_card = cards
                .iter()
                .find(|card| card.identity == "dir:deadbeef0000")
                .expect("other card");
            assert!(
                !other_card.is_home_project,
                "a project outside home must stay addable to a workspace"
            );
        });
    }

    #[test]
    fn get_project_cards_flags_a_card_whose_directory_is_the_home_directory() {
        with_temp_data_home(|data_home| {
            let home = dirs::home_dir().expect("home dir");
            let home_path = std::fs::canonicalize(&home)
                .expect("canonical home")
                .to_string_lossy()
                .to_string();

            let context = create_context_db(data_home, true);
            insert_session_project(&context, "ses_home", "opencode2", "dir:0123456789ab");
            context
                .execute(
                    "INSERT INTO memories (project_path, status) VALUES ('dir:0123456789ab', 'active')",
                    [],
                )
                .expect("insert memory");

            let oc = create_opencode2_db(data_home);
            oc.execute(
                "INSERT INTO project (id, name, worktree) VALUES ('p_home', NULL, ?1)",
                [home_path.as_str()],
            )
            .expect("insert project");
            oc.execute(
                "INSERT INTO session_v2
                 (id, title, project_id, directory, time_updated, time_archived)
                 VALUES ('ses_home', 'Home', 'p_home', ?1, 100, NULL)",
                [home_path.as_str()],
            )
            .expect("insert session");
            drop(oc);

            let cards = get_project_cards(&context);
            assert_eq!(cards.len(), 1);
            assert_eq!(cards[0].primary_path, home_path);
            assert!(
                cards[0].is_home_project,
                "a project whose resolved directory is home must be flagged"
            );
        });
    }

    #[test]
    fn source_tree_does_not_spawn_git_for_identity_resolution() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let needle = ["Command::new(", "\"git\"", ")"].concat();
        let mut offenders = Vec::new();

        fn visit(dir: &Path, needle: &str, offenders: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read source dir") {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                if path.is_dir() {
                    if path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name == "target")
                    {
                        continue;
                    }
                    visit(&path, needle, offenders);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).expect("read rust source");
                    if text.contains(needle) {
                        offenders.push(path);
                    }
                }
            }
        }

        visit(root, &needle, &mut offenders);
        assert!(
            offenders.is_empty(),
            "dashboard source must not spawn git: {offenders:?}"
        );
    }
}

#[cfg(test)]
mod list_sessions_paged_tests {
    use super::*;

    fn make_rows(count: usize) -> Vec<SessionRow> {
        (0..count)
            .map(|idx| SessionRow {
                harness: if idx % 2 == 0 {
                    Harness::Opencode
                } else {
                    Harness::Pi
                },
                session_id: format!("session-{idx:02}"),
                title: format!("Session {idx}"),
                project_identity: if idx % 3 == 0 {
                    "project-a"
                } else {
                    "project-b"
                }
                .to_string(),
                project_display: "Project".to_string(),
                last_activity_ms: (1000 - idx) as i64,
                is_subagent: idx % 4 == 0,
            })
            .collect()
    }

    #[test]
    fn paging_unset_returns_full_list_like_list_all_sessions() {
        let rows = make_rows(12);
        let paged = page_session_rows(rows.clone(), None, None);

        assert_eq!(paged.total, rows.len() as u32);
        assert!(!paged.has_more);
        assert_eq!(
            paged
                .rows
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            rows.iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn paging_slices_rows_and_reports_has_more() {
        let rows = make_rows(12);
        let first = page_session_rows(rows.clone(), Some(0), Some(5));
        let second = page_session_rows(rows.clone(), Some(5), Some(5));
        let past_end = page_session_rows(rows, Some(20), Some(5));

        assert_eq!(first.rows.len(), 5);
        assert_eq!(first.rows[0].session_id, "session-00");
        assert!(first.has_more);
        assert_eq!(second.rows.len(), 5);
        assert_eq!(second.rows[0].session_id, "session-05");
        assert!(second.has_more);
        assert!(past_end.rows.is_empty());
        assert!(!past_end.has_more);
    }

    #[test]
    fn total_reflects_filtered_rows_before_paging() {
        let filter = SessionFilter {
            project_identity: Some("project-a".to_string()),
            ..SessionFilter::default()
        };
        let filtered: Vec<SessionRow> = make_rows(12)
            .into_iter()
            .filter(|row| session_matches_filter(row, &filter))
            .collect();
        let paged = page_session_rows(filtered, Some(0), Some(2));

        assert_eq!(paged.total, 4);
        assert_eq!(paged.rows.len(), 2);
        assert!(paged.has_more);
    }
}

#[cfg(test)]
mod clean_pi_title_tests {
    use super::clean_pi_title;

    #[test]
    fn explicit_session_name_wins() {
        assert_eq!(
            clean_pi_title(Some("My Session".into()), "anything"),
            "My Session"
        );
    }

    #[test]
    fn empty_session_name_is_ignored() {
        assert_eq!(clean_pi_title(Some("   ".into()), "fallback"), "fallback");
    }

    #[test]
    fn first_message_is_returned_when_no_banner() {
        assert_eq!(
            clean_pi_title(None, "implementing the new feature"),
            "implementing the new feature"
        );
    }

    #[test]
    fn migration_banner_is_stripped() {
        let banner = "<!-- migrated from OpenCode session ses_abc at 2026-05-01T16:48:44.508Z --> The following conversation was migrated from a different harness. Reasoning context from prior turns may be incomplete; tool calls reference tools that may not exist in this environment.";
        assert_eq!(clean_pi_title(None, banner), "Migrated session");
    }

    #[test]
    fn migration_banner_with_trailing_text_uses_trailing_text() {
        let banner = "<!-- migrated from OpenCode session ses_abc at 2026-05-01T16:48:44.508Z --> The following conversation was migrated from a different harness. Reasoning context from prior turns may be incomplete; tool calls reference tools that may not exist in this environment. Plan compaction-marker rollout";
        assert_eq!(
            clean_pi_title(None, banner),
            "Plan compaction-marker rollout"
        );
    }

    #[test]
    fn unknown_html_comment_is_passed_through_after_strip() {
        let text = "<!-- some other note --> real intent";
        assert_eq!(clean_pi_title(None, text), "real intent");
    }
}

#[cfg(test)]
mod compartment_time_tests {
    use super::*;
    use rusqlite::ffi;
    use std::cell::Cell;
    use std::ffi::{c_int, c_uint, c_void};

    fn compartment(start: Option<&str>, end: Option<&str>) -> Compartment {
        Compartment {
            id: 1,
            session_id: "s".into(),
            sequence: 1,
            start_message: 1,
            end_message: 2,
            start_message_id: start.map(str::to_owned),
            end_message_id: end.map(str::to_owned),
            title: String::new(),
            content: String::new(),
            created_at: 0,
            start_time: None,
            end_time: None,
            importance: 50,
            episode_type: None,
            p1: None,
            p2: None,
            p3: None,
            p4: None,
            legacy: 0,
        }
    }

    unsafe extern "C" fn count_statement(
        _: c_uint,
        state: *mut c_void,
        _: *mut c_void,
        _: *mut c_void,
    ) -> c_int {
        // The test keeps the counter alive for the lifetime of the connection.
        let count = unsafe { &*state.cast::<Cell<usize>>() };
        count.set(count.get() + 1);
        0
    }

    #[test]
    fn compartment_times_use_one_statement_for_both_boundaries() {
        for (generation, table) in [
            (OpenCodeStoreGeneration::V1, "message"),
            (OpenCodeStoreGeneration::V2, "session_message"),
        ] {
            let count = Cell::new(0_usize);
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE {table} (id TEXT PRIMARY KEY, time_created INTEGER);
                 INSERT INTO {table} VALUES ('first', 100), ('last', 200), ('null-time', NULL);"
            ))
            .unwrap();
            let mut compartments = [
                compartment(Some("first"), Some("last")),
                compartment(Some("last"), Some("missing")),
                compartment(None, Some("null-time")),
            ];

            // SAFETY: SQLite calls the counter synchronously on this test's thread.
            // The counter outlives the connection even if the helper panics.
            unsafe {
                let db = conn.handle();
                assert_eq!(
                    ffi::sqlite3_trace_v2(
                        db,
                        ffi::SQLITE_TRACE_STMT as c_uint,
                        Some(count_statement),
                        (&count as *const Cell<usize>).cast_mut().cast(),
                    ),
                    ffi::SQLITE_OK
                );
                fill_opencode_compartment_times(&conn, generation, &mut compartments);
                ffi::sqlite3_trace_v2(db, 0, None, std::ptr::null_mut());
            }

            assert_eq!(
                compartments.map(|comp| (comp.start_time, comp.end_time)),
                [(Some(100), Some(200)), (Some(200), None), (None, None)]
            );
            assert_eq!(count.get(), 1, "{table} boundary timestamp statements");
        }
    }
}

#[cfg(test)]
mod load_messages_tests {
    use super::*;
    use rusqlite::Connection;

    /// Build a minimal in-memory OpenCode-shaped DB so we can exercise
    /// `load_opencode_messages` against the same schema OpenCode uses.
    fn make_test_db() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            CREATE TABLE part (
                id TEXT PRIMARY KEY,
                message_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );",
        )
        .expect("create schema");
        conn
    }

    fn insert_message(conn: &Connection, id: &str, role: &str, time: i64) {
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, 'ses_test', ?2, ?3)",
            (id, time, format!(r#"{{"role":"{}","time":{{"created":{}}}}}"#, role, time)),
        )
        .expect("insert message");
    }

    fn insert_part(conn: &Connection, id: &str, message_id: &str, time: i64, data: &str) {
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, 'ses_test', ?3, ?3, ?4)",
            (id, message_id, time, data),
        )
        .expect("insert part");
    }

    #[test]
    fn session_message_payload_contains_only_view_fields() {
        let conn = make_test_db();
        conn.execute(
            "INSERT INTO message VALUES ('m1', 'ses_test', 100, ?1)",
            [serde_json::json!({
                "role": "user",
                "content": "legacy preview",
                "metadata": "unused".repeat(1024),
            })
            .to_string()],
        )
        .unwrap();
        let messages = load_opencode_messages(&conn, OpenCodeStoreGeneration::V1, "ses_test")
            .expect("load messages");
        let payload = serde_json::to_value(messages).unwrap();
        assert!(
            payload[0].get("raw_json").is_none(),
            "raw_json crossed the dashboard IPC boundary"
        );
        assert_eq!(
            payload,
            serde_json::json!([{
                "message_id": "m1",
                "timestamp_ms": 100,
                "role": "user",
                "text_preview": "legacy preview",
            }])
        );
    }

    #[test]
    fn aggregates_text_parts_into_preview() {
        let conn = make_test_db();
        insert_message(&conn, "msg_user_1", "user", 100);
        insert_part(
            &conn,
            "prt_1",
            "msg_user_1",
            100,
            r#"{"type":"text","text":"hello world"}"#,
        );

        let messages =
            load_opencode_messages(&conn, OpenCodeStoreGeneration::V1, "ses_test").expect("load");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].text_preview, "hello world");
    }

    #[test]
    fn concatenates_multiple_text_parts() {
        let conn = make_test_db();
        insert_message(&conn, "msg_assistant_1", "assistant", 200);
        insert_part(
            &conn,
            "prt_a",
            "msg_assistant_1",
            200,
            r#"{"type":"text","text":"first chunk"}"#,
        );
        insert_part(
            &conn,
            "prt_b",
            "msg_assistant_1",
            201,
            r#"{"type":"text","text":"second chunk"}"#,
        );

        let messages =
            load_opencode_messages(&conn, OpenCodeStoreGeneration::V1, "ses_test").expect("load");
        assert_eq!(messages.len(), 1);
        // GROUP_CONCAT does not guarantee order across SQLite versions; both
        // halves must be present and joined by the configured separator.
        assert!(
            messages[0].text_preview.contains("first chunk"),
            "preview missing first chunk: {:?}",
            messages[0].text_preview
        );
        assert!(
            messages[0].text_preview.contains("second chunk"),
            "preview missing second chunk: {:?}",
            messages[0].text_preview
        );
    }

    #[test]
    fn skips_non_text_parts() {
        let conn = make_test_db();
        insert_message(&conn, "msg_assistant_2", "assistant", 300);
        insert_part(
            &conn,
            "prt_tool",
            "msg_assistant_2",
            300,
            r#"{"type":"tool","callID":"x","tool":"read"}"#,
        );
        insert_part(
            &conn,
            "prt_step",
            "msg_assistant_2",
            301,
            r#"{"type":"step-finish","reason":"tool-calls"}"#,
        );
        insert_part(
            &conn,
            "prt_reasoning",
            "msg_assistant_2",
            302,
            r#"{"type":"reasoning","text":"internal thinking"}"#,
        );
        insert_part(
            &conn,
            "prt_text",
            "msg_assistant_2",
            303,
            r#"{"type":"text","text":"public answer"}"#,
        );

        let messages =
            load_opencode_messages(&conn, OpenCodeStoreGeneration::V1, "ses_test").expect("load");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text_preview, "public answer");
        assert!(!messages[0].text_preview.contains("internal thinking"));
        assert!(!messages[0].text_preview.contains("read"));
    }

    #[test]
    fn empty_preview_when_no_text_parts() {
        let conn = make_test_db();
        insert_message(&conn, "msg_tool_only", "assistant", 400);
        insert_part(
            &conn,
            "prt_tool_only",
            "msg_tool_only",
            400,
            r#"{"type":"tool","callID":"x","tool":"read"}"#,
        );

        let messages =
            load_opencode_messages(&conn, OpenCodeStoreGeneration::V1, "ses_test").expect("load");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text_preview, "");
    }

    #[test]
    fn orders_messages_by_time_created() {
        let conn = make_test_db();
        insert_message(&conn, "msg_late", "user", 1000);
        insert_message(&conn, "msg_early", "user", 100);
        insert_part(
            &conn,
            "prt_late",
            "msg_late",
            1000,
            r#"{"type":"text","text":"late"}"#,
        );
        insert_part(
            &conn,
            "prt_early",
            "msg_early",
            100,
            r#"{"type":"text","text":"early"}"#,
        );

        let messages =
            load_opencode_messages(&conn, OpenCodeStoreGeneration::V1, "ses_test").expect("load");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text_preview, "early");
        assert_eq!(messages[1].text_preview, "late");
    }

    #[test]
    fn normalizes_whitespace_and_truncates_to_500_chars() {
        let conn = make_test_db();
        let long_text = "x".repeat(700);
        insert_message(&conn, "msg_long", "user", 100);
        insert_part(
            &conn,
            "prt_long",
            "msg_long",
            100,
            &format!(r#"{{"type":"text","text":"{}"}}"#, long_text),
        );

        let messages =
            load_opencode_messages(&conn, OpenCodeStoreGeneration::V1, "ses_test").expect("load");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text_preview.chars().count(), 500);
    }

    #[test]
    fn ignores_parts_belonging_to_other_messages() {
        let conn = make_test_db();
        insert_message(&conn, "msg_a", "user", 100);
        insert_message(&conn, "msg_b", "user", 200);
        insert_part(
            &conn,
            "prt_a",
            "msg_a",
            100,
            r#"{"type":"text","text":"text for a"}"#,
        );
        insert_part(
            &conn,
            "prt_b",
            "msg_b",
            200,
            r#"{"type":"text","text":"text for b"}"#,
        );

        let messages =
            load_opencode_messages(&conn, OpenCodeStoreGeneration::V1, "ses_test").expect("load");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text_preview, "text for a");
        assert_eq!(messages[1].text_preview, "text for b");
    }
}

#[cfg(test)]
mod cache_turn_tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn raw(
        harness: Harness,
        message_id: &str,
        session_id: &str,
        timestamp: i64,
        input: i64,
        cache_read: i64,
        cache_write: i64,
        total: i64,
        finish: Option<&str>,
    ) -> RawDbCacheEvent {
        RawDbCacheEvent {
            harness,
            message_id: message_id.to_string(),
            session_id: session_id.to_string(),
            timestamp,
            input_tokens: input,
            cache_read,
            cache_write,
            total_tokens: total,
            agent: None,
            finish: finish.map(|s| s.to_string()),
            native_turn_id: None,
            context_limit: None,
            provider: None,
            model: None,
            broca: None,
            cache_reported: true,
        }
    }

    fn with_native_turn(mut event: RawDbCacheEvent, turn_id: &str) -> RawDbCacheEvent {
        event.native_turn_id = Some(turn_id.to_string());
        event
    }

    fn turn_summary_event(events: &[DbCacheEvent]) -> Option<&DbCacheEvent> {
        fn rank(severity: &str) -> u8 {
            match severity {
                "full_bust" => 6,
                "bust" => 5,
                "warming" => 4,
                "warning" => 3,
                "stable" => 2,
                "info" => 1,
                _ => 0,
            }
        }

        events.iter().fold(None, |winner, event| match winner {
            None => Some(event),
            Some(current)
                if rank(event.severity.as_str()) > rank(current.severity.as_str())
                    || (rank(event.severity.as_str()) == rank(current.severity.as_str())
                        && event.timestamp >= current.timestamp) =>
            {
                Some(event)
            }
            Some(current) => Some(current),
        })
    }

    #[test]
    fn first_event_is_new_turn() {
        let rows = vec![raw(
            Harness::Opencode,
            "m1",
            "s1",
            100,
            10,
            80,
            10,
            100,
            Some("stop"),
        )];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events.len(), 1);
        assert!(events[0].is_turn_start);
        assert_eq!(events[0].turn_id, "m1");
    }

    #[test]
    fn opencode_session_query_uses_parent_id_as_the_native_turn() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                data TEXT NOT NULL
            );",
        )
        .unwrap();
        for (message_id, timestamp) in [("assistant-1", 100), ("assistant-2", 200)] {
            conn.execute(
                "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
                params![
                    message_id,
                    "s1",
                    timestamp,
                    serde_json::json!({
                        "role": "assistant",
                        "parentID": "user-1",
                        "finish": "stop",
                        "tokens": { "input": 10, "cache": { "read": 80, "write": 10 }, "total": 100 }
                    })
                    .to_string()
                ],
            )
            .unwrap();
        }

        let events = get_opencode_session_cache_events_from_conn(
            &conn,
            OpenCodeStoreGeneration::V1,
            "s1",
            Some(10),
            None,
        );
        assert_eq!(events.len(), 2);
        assert!(events[0].is_turn_start);
        assert!(!events[1].is_turn_start);
        assert!(events.iter().all(|event| event.turn_id == "user-1"));
    }

    #[test]
    fn opencode_and_pi_events_carry_their_provider_and_model() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                                   time_created INTEGER NOT NULL, data TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, data) VALUES ('a1', 's1', 100, ?1)",
            params![serde_json::json!({
                "role": "assistant", "providerID": "anthropic", "modelID": "claude-opus-5",
                "tokens": { "input": 10, "cache": { "read": 80, "write": 10 }, "total": 100 }
            })
            .to_string()],
        )
        .unwrap();
        let events = get_opencode_session_cache_events_from_conn(
            &conn,
            OpenCodeStoreGeneration::V1,
            "s1",
            Some(10),
            None,
        );
        assert_eq!(events[0].provider.as_deref(), Some("anthropic"));
        assert_eq!(events[0].model.as_deref(), Some("claude-opus-5"));

        let pi_entry = serde_json::json!({
            "type": "message",
            "message": {"role": "assistant", "provider": "openai", "model": "gpt-6"}
        });
        assert_eq!(
            pi_message_provider_model(&pi_entry),
            (Some("openai".to_string()), Some("gpt-6".to_string()))
        );
        assert_eq!(
            pi_message_provider_model(&serde_json::json!({"message": {}})),
            (None, None)
        );
    }

    #[test]
    fn native_opencode_parent_id_overrides_finish_heuristics() {
        let rows = vec![
            with_native_turn(
                raw(
                    Harness::Opencode,
                    "assistant-1",
                    "s1",
                    100,
                    10,
                    80,
                    10,
                    100,
                    Some("tool-calls"),
                ),
                "user-1",
            ),
            with_native_turn(
                raw(
                    Harness::Opencode,
                    "assistant-2",
                    "s1",
                    100,
                    10,
                    85,
                    5,
                    100,
                    Some("tool-calls"),
                ),
                "user-2",
            ),
        ];

        let events = build_db_cache_events(rows, false);
        assert_eq!(events.iter().filter(|event| event.is_turn_start).count(), 2);
        assert_eq!(
            events
                .iter()
                .map(|event| event.turn_id.as_str())
                .collect::<HashSet<_>>(),
            HashSet::from(["user-1", "user-2"]),
            "queued users with colliding timestamps remain distinct native turns"
        );
    }

    #[test]
    fn native_opencode_parent_groups_every_request_in_a_multi_step_turn() {
        let rows = vec![
            with_native_turn(
                raw(
                    Harness::Opencode,
                    "assistant-1",
                    "s1",
                    100,
                    10,
                    80,
                    10,
                    100,
                    Some("stop"),
                ),
                "user-1",
            ),
            with_native_turn(
                raw(
                    Harness::Opencode,
                    "assistant-2",
                    "s1",
                    200,
                    10,
                    85,
                    5,
                    100,
                    Some("stop"),
                ),
                "user-1",
            ),
        ];

        let events = build_db_cache_events(rows, false);
        assert!(events[0].is_turn_start);
        assert!(!events[1].is_turn_start);
        assert!(events.iter().all(|event| event.turn_id == "user-1"));
    }

    #[test]
    fn jsonl_tool_continuation_finish_values_group_requests() {
        for (harness, finish) in [(Harness::Pi, "toolUse"), (Harness::ClaudeCode, "tool_use")] {
            let rows = vec![
                raw(harness, "m1", "s1", 100, 10, 80, 10, 100, Some(finish)),
                raw(harness, "m2", "s1", 200, 10, 85, 5, 100, Some("stop")),
            ];
            let events = build_db_cache_events(rows, false);
            assert!(events[0].is_turn_start, "{harness:?}");
            assert!(!events[1].is_turn_start, "{harness:?}");
            assert_eq!(events[0].turn_id, events[1].turn_id, "{harness:?}");
        }
    }

    #[test]
    fn tool_calls_continuation_same_turn() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                10,
                80,
                10,
                100,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                10,
                85,
                5,
                100,
                Some("stop"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events.len(), 2);
        assert!(events[0].is_turn_start);
        assert!(!events[1].is_turn_start);
        assert_eq!(events[0].turn_id, "m1");
        assert_eq!(events[1].turn_id, "m1");
    }

    #[test]
    fn stop_then_new_turn() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                10,
                80,
                10,
                100,
                Some("stop"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                10,
                80,
                10,
                100,
                Some("stop"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events.len(), 2);
        assert!(events[0].is_turn_start);
        assert!(events[1].is_turn_start);
        assert_eq!(events[0].turn_id, "m1");
        assert_eq!(events[1].turn_id, "m2");
    }

    #[test]
    fn end_turn_acts_like_stop() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                10,
                80,
                10,
                100,
                Some("end_turn"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                10,
                80,
                10,
                100,
                Some("tool-calls"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert!(events[0].is_turn_start);
        assert!(events[1].is_turn_start);
    }

    #[test]
    fn interleaved_sessions_keep_per_session_turns() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "a1",
                "s1",
                100,
                10,
                80,
                10,
                100,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "b1",
                "s2",
                101,
                10,
                80,
                10,
                100,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "a2",
                "s1",
                200,
                10,
                85,
                5,
                100,
                Some("stop"),
            ),
            raw(
                Harness::Opencode,
                "b2",
                "s2",
                201,
                10,
                85,
                5,
                100,
                Some("stop"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events[0].turn_id, "a1");
        assert_eq!(events[1].turn_id, "b1");
        assert_eq!(events[2].turn_id, "a1");
        assert_eq!(events[3].turn_id, "b1");
    }

    #[test]
    fn multi_step_turn_worst_event_carries_its_own_cause() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                10,
                200,
                100,
                310,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                10,
                0,
                0,
                10,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m3",
                "s1",
                300,
                10,
                10,
                0,
                20,
                Some("stop"),
            ),
        ];
        let decisions = HashMap::from([(
            (Harness::Opencode, "s1".to_string(), "m2".to_string()),
            TransformDecisionCause {
                decision: "execute".to_string(),
                materialize_reason: Some("pressure_refold".to_string()),
                emergency: false,
            },
        )]);

        let events = build_db_cache_events_with_decisions(rows, true, Some(decisions));
        let winner = turn_summary_event(&events).expect("turn has events");
        assert_eq!(winner.message_id, "m2");
        assert_eq!(winner.severity, "full_bust");
        assert_eq!(winner.cause.as_deref(), Some("Compaction pressure"));
    }

    #[test]
    fn multi_step_turn_severity_tie_uses_newest_cause() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                10,
                200,
                100,
                310,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                10,
                50,
                10,
                70,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m3",
                "s1",
                300,
                10,
                10,
                0,
                20,
                Some("stop"),
            ),
        ];
        let decisions = HashMap::from([
            (
                (Harness::Opencode, "s1".to_string(), "m2".to_string()),
                TransformDecisionCause {
                    decision: "execute".to_string(),
                    materialize_reason: Some("pressure_refold".to_string()),
                    emergency: false,
                },
            ),
            (
                (Harness::Opencode, "s1".to_string(), "m3".to_string()),
                TransformDecisionCause {
                    decision: "defer".to_string(),
                    materialize_reason: Some("explicit_flush".to_string()),
                    emergency: false,
                },
            ),
        ]);

        let events = build_db_cache_events_with_decisions(rows, true, Some(decisions));
        assert_eq!(events[1].severity, "bust");
        assert_eq!(events[2].severity, "bust");
        let winner = turn_summary_event(&events).expect("turn has events");
        assert_eq!(winner.message_id, "m3");
        assert_eq!(winner.cause.as_deref(), Some("Manual flush"));
    }

    #[test]
    fn cache_read_drop_classifies_as_bust() {
        // m1: read=120, write=20 → expected next prefix = 120 + 20 = 140.
        // m2: read=50 → retention = 50/140 = 0.357 < 0.80 → bust (the cached
        //     prefix shrank). Previously this was masked as "warming"; a real
        //     prefix loss should read as a bust.
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                10,
                120,
                20,
                150,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                10,
                50,
                90,
                150,
                Some("stop"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events[1].severity, "bust");
    }

    #[test]
    fn cache_read_grows_as_expected_stays_stable() {
        // m1: read=135, write=5 → expected next prefix = 140.
        // m2: read=140 → retention = 1.0 → stable.
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                10,
                135,
                5,
                150,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                10,
                140,
                5,
                155,
                Some("stop"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        // First-in-window with no baseline defaults benign.
        assert_eq!(events[0].severity, "stable");
        assert_eq!(events[1].severity, "stable");
    }

    #[test]
    fn big_input_does_not_false_warn() {
        // The core fix: a step that merely ADDS a large uncached input (a 30k
        // file read / tool result) is NOT a cache bust. m1 establishes a 200k
        // prefix; m2 reads a 30k file (input jumps) but the cached prefix holds.
        // Old single-row ratio: 201000/(30000+201000+1000)=0.866 → WARNING.
        // New cross-step retention: 201000/(200000+1000)=1.0 → STABLE.
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                2,
                200_000,
                1_000,
                201_102,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                30_000,
                201_000,
                1_000,
                232_200,
                Some("tool-calls"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events[1].severity, "stable");
    }

    #[test]
    fn cache_read_to_zero_is_full_bust() {
        // m1 established a prefix; m2 reads nothing from cache → full_bust.
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                2,
                200_000,
                1_000,
                201_102,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                205_000,
                0,
                0,
                205_500,
                Some("stop"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events[1].severity, "full_bust");
    }

    #[test]
    fn transform_decision_cause_mapping_uses_canonical_reasons() {
        assert_eq!(
            transform_decision_cause(Some(&TransformDecisionCause {
                decision: "execute".to_string(),
                materialize_reason: None,
                emergency: false,
            }))
            .as_deref(),
            Some("Execute pass (reclaimed tool output)")
        );
        assert_eq!(
            transform_decision_cause(Some(&TransformDecisionCause {
                decision: "defer".to_string(),
                materialize_reason: Some("system_hash".to_string()),
                emergency: false,
            }))
            .as_deref(),
            Some("System prompt change")
        );
        assert_eq!(
            transform_decision_cause(Some(&TransformDecisionCause {
                decision: "execute".to_string(),
                materialize_reason: Some("pressure_refold".to_string()),
                emergency: false,
            }))
            .as_deref(),
            Some("Compaction pressure")
        );
        assert_eq!(
            transform_decision_cause(Some(&TransformDecisionCause {
                decision: "defer".to_string(),
                materialize_reason: None,
                emergency: true,
            }))
            .as_deref(),
            Some("Compaction pressure")
        );
        assert_eq!(transform_decision_cause(None), None);
    }

    #[test]
    fn message_id_join_picks_matching_transform_decision_cause() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                2,
                200_000,
                1_000,
                201_102,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                205_000,
                0,
                0,
                205_500,
                Some("stop"),
            ),
        ];
        let mut decisions = HashMap::new();
        decisions.insert(
            (Harness::Opencode, "s1".to_string(), "m2".to_string()),
            TransformDecisionCause {
                decision: "defer".to_string(),
                materialize_reason: Some("explicit_flush".to_string()),
                emergency: false,
            },
        );

        let events = build_db_cache_events_with_decisions(rows, true, Some(decisions));
        assert_eq!(events[1].severity, "full_bust");
        assert_eq!(events[1].cause.as_deref(), Some("Manual flush"));
    }

    #[test]
    fn rust_module_reasons_are_labeled_and_unknown_reasons_are_preserved() {
        for (reason, label) in [
            ("m1_delta", "M1 delta"),
            ("ttl_expiry", "TTL expiry"),
            ("epoch_change", "Epoch change"),
            ("coverage_fold", "Coverage fold"),
            ("profile_transition", "Profile transition"),
            ("tag_identity_repair", "Tag identity repair"),
            ("latest_turn_thinking_removed", "Rejected thinking removed"),
        ] {
            let cause = TransformDecisionCause {
                decision: "execute".to_string(),
                materialize_reason: Some(reason.to_string()),
                emergency: false,
            };
            assert_eq!(
                transform_decision_cause(Some(&cause)).as_deref(),
                Some(label)
            );
        }

        let unknown = TransformDecisionCause {
            decision: "execute".to_string(),
            materialize_reason: Some("future_module_reason".to_string()),
            emergency: false,
        };
        assert_eq!(
            transform_decision_cause(Some(&unknown)).as_deref(),
            Some("future_module_reason")
        );
    }

    #[test]
    fn bust_without_transform_decision_is_unattributed() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                2,
                200_000,
                1_000,
                201_102,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                205_000,
                0,
                0,
                205_500,
                Some("stop"),
            ),
        ];
        let events = build_db_cache_events_with_decisions(rows, true, Some(HashMap::new()));
        assert_eq!(events[1].severity, "full_bust");
        assert_eq!(
            events[1].cause.as_deref(),
            Some(UNATTRIBUTED_CACHE_BUST_CAUSE)
        );
    }

    #[test]
    fn missing_transform_decision_after_mc_activity_is_unattributed() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                2,
                200_000,
                1_000,
                201_102,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                205_000,
                0,
                0,
                205_500,
                Some("stop"),
            ),
        ];
        let mut decisions = HashMap::new();
        decisions.insert(
            (Harness::Opencode, "s1".to_string(), "m1".to_string()),
            TransformDecisionCause {
                decision: "defer".to_string(),
                materialize_reason: None,
                emergency: false,
            },
        );

        let events = build_db_cache_events_with_decisions(rows, true, Some(decisions));
        assert_eq!(events[1].severity, "full_bust");
        assert_eq!(
            events[1].cause.as_deref(),
            Some(UNATTRIBUTED_CACHE_BUST_CAUSE)
        );
    }

    #[test]
    fn steady_state_missing_transform_decision_has_no_alarm_cause() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                10,
                135,
                5,
                150,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                10,
                140,
                5,
                155,
                Some("stop"),
            ),
        ];
        let decisions = HashMap::from([(
            (Harness::Opencode, "s1".to_string(), "m1".to_string()),
            TransformDecisionCause {
                decision: "defer".to_string(),
                materialize_reason: None,
                emergency: false,
            },
        )]);

        let events = build_db_cache_events_with_decisions(rows, true, Some(decisions));
        assert_eq!(events[1].severity, "stable");
        assert_eq!(events[1].cause, None);
    }

    #[test]
    fn recorded_transform_error_is_fail_open_cause() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                2,
                200_000,
                1_000,
                201_102,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                205_000,
                0,
                0,
                205_500,
                Some("stop"),
            ),
        ];
        let decisions = HashMap::from([(
            (Harness::Opencode, "s1".to_string(), "m2".to_string()),
            TransformDecisionCause {
                decision: "error".to_string(),
                materialize_reason: None,
                emergency: false,
            },
        )]);

        let events = build_db_cache_events_with_decisions(rows, true, Some(decisions));
        assert_eq!(events[1].severity, "full_bust");
        assert_eq!(
            events[1].cause.as_deref(),
            Some(MC_TRANSFORM_FAILED_OPEN_CAUSE)
        );
    }

    #[test]
    fn session_transform_error_is_fail_open_cause() {
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                2,
                200_000,
                1_000,
                201_102,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                205_000,
                0,
                0,
                205_500,
                Some("stop"),
            ),
        ];
        let failures = HashSet::from([(Harness::Opencode, "s1".to_string())]);

        let events = build_db_cache_events_with_attribution(
            rows,
            true,
            Some(HashMap::new()),
            Some(failures),
            Some(HashMap::new()),
        );
        assert_eq!(events[1].severity, "full_bust");
        assert_eq!(
            events[1].cause.as_deref(),
            Some(MC_TRANSFORM_FAILED_OPEN_CAUSE)
        );
    }

    // ── Provider-side cache losses (idle expiry, provider cache miss) ──
    //
    // Fixtures model an Anthropic OpenCode session with a large cached prompt:
    // the warm request read 682k from the cache (prompt total 695,053, so the
    // short-read floor is 694,989), and the busting request read 0 cached + 4
    // uncached tokens and rewrote its whole prompt, which grew to 695,104.

    const T0: i64 = 1_760_000_000_000;
    const SECOND: i64 = 1_000;

    fn anthropic_step(
        message_id: &str,
        timestamp: i64,
        input: i64,
        read: i64,
        write: i64,
    ) -> RawDbCacheEvent {
        let mut event = raw(
            Harness::Opencode,
            message_id,
            "s1",
            timestamp,
            input,
            read,
            write,
            input + read + write,
            Some("stop"),
        );
        event.provider = Some("anthropic".to_string());
        event
    }

    /// A warm Anthropic request, then one `gap_ms` later that read nothing and
    /// rewrote a prompt no smaller than the previous one.
    fn warm_then_cold(gap_ms: i64) -> Vec<RawDbCacheEvent> {
        warm_then_cold_rewriting(gap_ms, 695_100)
    }

    /// Like `warm_then_cold`, with the busting request writing `rewritten`
    /// tokens (its prompt total is `rewritten + 4`).
    fn warm_then_cold_rewriting(gap_ms: i64, rewritten: i64) -> Vec<RawDbCacheEvent> {
        vec![
            anthropic_step("m1", T0, 3, 682_000, 13_050),
            anthropic_step("m2", T0 + gap_ms, 4, 0, rewritten),
        ]
    }

    fn decision(decision: &str, reason: Option<&str>) -> TransformDecisionCause {
        TransformDecisionCause {
            decision: decision.to_string(),
            materialize_reason: reason.map(str::to_string),
            emergency: false,
        }
    }

    /// Attribute `rows` (session `s1`) with an optional decision on `m2` and the
    /// session's recorded `cache_ttl`, without reading any store.
    fn attribute(
        rows: Vec<RawDbCacheEvent>,
        m2_decision: Option<TransformDecisionCause>,
        recorded_ttl: Option<&str>,
    ) -> Vec<DbCacheEvent> {
        let decisions = m2_decision
            .map(|row| {
                HashMap::from([((Harness::Opencode, "s1".to_string(), "m2".to_string()), row)])
            })
            .unwrap_or_default();
        let ttls = recorded_ttl
            .map(|ttl| HashMap::from([((Harness::Opencode, "s1".to_string()), ttl.to_string())]))
            .unwrap_or_default();
        build_db_cache_events_with_attribution(
            rows,
            true,
            Some(decisions),
            Some(HashSet::new()),
            Some(ttls),
        )
    }

    fn m2_cause(events: &[DbCacheEvent]) -> Option<&str> {
        let m2 = events
            .iter()
            .find(|event| event.message_id == "m2")
            .expect("m2 event");
        m2.cause.as_deref()
    }

    #[test]
    fn passes_that_changed_nothing_are_not_a_cause() {
        // Rust SOFT+ replay, raw pass-through, full-sync, and a frozen-replay
        // release that changed no block all served the bytes the provider had.
        for row in [
            decision("defer", None),
            decision("passthrough", Some("pending_rewrite")),
            decision("need_full_sync", None),
            decision("unknown", Some("marker_admission_failed")),
            decision(
                "passthrough",
                Some("lkg_frozen_release:raw_replay_gap;first_changed=none"),
            ),
        ] {
            assert_eq!(transform_decision_cause(Some(&row)), None, "{row:?}");
        }
        // A frozen-replay release that changed a block, and every rebuild
        // reason, still explain the loss.
        let release = "lkg_frozen_release:raw_replay_gap;first_changed=msg_9#0";
        assert_eq!(
            transform_decision_cause(Some(&decision("passthrough", Some(release)))).as_deref(),
            Some(release)
        );
        assert_eq!(
            transform_decision_cause(Some(&decision("defer", Some("explicit_flush")))).as_deref(),
            Some("Manual flush")
        );
        assert_eq!(
            transform_decision_cause(Some(&decision("execute", Some("m1_delta")))).as_deref(),
            Some("M1 delta")
        );
    }

    #[test]
    fn system_hash_is_a_system_prompt_change_whatever_the_pass_did() {
        // The plugin records system_hash on deferred, pass-through and
        // placeholder rows too: the changed prompt rewrites the provider cache.
        for kind in ["defer", "passthrough", "unknown", "execute"] {
            assert_eq!(
                transform_decision_cause(Some(&decision(kind, Some("system_hash")))).as_deref(),
                Some("System prompt change"),
                "{kind}"
            );
        }
        // Ten seconds after a warm read, the recorded cause wins over the
        // provider-miss label.
        let events = attribute(
            warm_then_cold(10 * SECOND),
            Some(decision("passthrough", Some("system_hash"))),
            Some("never"),
        );
        assert_eq!(m2_cause(&events), Some("System prompt change"));
    }

    #[test]
    fn no_change_pass_is_never_shown_as_the_bust_cause() {
        // Reported: 248 and 183 min idle, `passthrough`/`pending_rewrite`.
        let row = decision("passthrough", Some("pending_rewrite"));
        let events = attribute(
            warm_then_cold(248 * MINUTE_MS),
            Some(row.clone()),
            Some("never"),
        );
        assert_eq!(events[1].severity, "full_bust");
        assert_eq!(
            m2_cause(&events),
            Some("Cache expired after 4 h 8 min idle")
        );
        let events = attribute(
            warm_then_cold(183 * MINUTE_MS),
            Some(row.clone()),
            Some("never"),
        );
        assert_eq!(
            m2_cause(&events),
            Some("Cache expired after 3 h 3 min idle")
        );
        // Reported: 6 min after a host restart. Neither bound applies, and the
        // pass-through's reason is not a cause either.
        let events = attribute(warm_then_cold(6 * MINUTE_MS), Some(row), Some("never"));
        assert_eq!(m2_cause(&events), Some(UNATTRIBUTED_CACHE_BUST_CAUSE));
        // A SOFT+ replay ten seconds after a warm read.
        let events = attribute(
            warm_then_cold(10 * SECOND),
            Some(decision("defer", None)),
            Some("never"),
        );
        assert_eq!(m2_cause(&events), Some(PROVIDER_CACHE_MISS_CAUSE));
    }

    #[test]
    fn unknown_ttl_uses_the_documented_bounds_and_is_silent_between_them() {
        // Reported: 0.1 min after a 380k warm read, no decision row.
        let events = attribute(warm_then_cold(6 * SECOND), None, Some("never"));
        assert_eq!(m2_cause(&events), Some(PROVIDER_CACHE_MISS_CAUSE));
        // Reported: 11.3 and 17.1 min, no decision row. Past Anthropic's 5 min
        // default but within its 1 h maximum: either cause is possible.
        for gap in [678 * SECOND, 1_026 * SECOND] {
            let events = attribute(warm_then_cold(gap), None, Some("never"));
            assert_eq!(m2_cause(&events), Some(UNATTRIBUTED_CACHE_BUST_CAUSE));
        }
        // No recorded TTL at all behaves the same.
        let events = attribute(warm_then_cold(6 * SECOND), None, None);
        assert_eq!(m2_cause(&events), Some(PROVIDER_CACHE_MISS_CAUSE));
        let events = attribute(warm_then_cold(61 * MINUTE_MS), None, None);
        assert_eq!(m2_cause(&events), Some("Cache expired after 61 min idle"));
    }

    #[test]
    fn documented_bounds_are_exclusive() {
        let cause_at =
            |gap| m2_cause(&attribute(warm_then_cold(gap), None, None)).map(str::to_string);
        let five = 5 * MINUTE_MS;
        let hour = 60 * MINUTE_MS;
        assert_eq!(
            cause_at(five - 1).as_deref(),
            Some(PROVIDER_CACHE_MISS_CAUSE)
        );
        assert_eq!(
            cause_at(five).as_deref(),
            Some(UNATTRIBUTED_CACHE_BUST_CAUSE)
        );
        assert_eq!(
            cause_at(hour).as_deref(),
            Some(UNATTRIBUTED_CACHE_BUST_CAUSE)
        );
        assert_eq!(
            cause_at(hour + 1).as_deref(),
            Some("Cache expired after 60 min idle")
        );
    }

    #[test]
    fn known_ttl_session_labels_against_its_own_ttl() {
        // MC recorded 5m: 6 min idle expired it, 4 min did not.
        let events = attribute(warm_then_cold(6 * MINUTE_MS), None, Some("5m"));
        assert_eq!(m2_cause(&events), Some("Cache expired after 6 min idle"));
        let events = attribute(warm_then_cold(4 * MINUTE_MS), None, Some("5m"));
        assert_eq!(m2_cause(&events), Some(PROVIDER_CACHE_MISS_CAUSE));
        // MC recorded 1h: 11 min is well inside it, so the loss is a miss.
        let events = attribute(warm_then_cold(11 * MINUTE_MS), None, Some("1h"));
        assert_eq!(m2_cause(&events), Some(PROVIDER_CACHE_MISS_CAUSE));
        // A recorded TTL applies even to a provider with no documented row.
        let mut rows = warm_then_cold(31 * MINUTE_MS);
        for row in &mut rows {
            row.provider = Some("openai".to_string());
        }
        let events = attribute(rows, None, Some("30m"));
        assert_eq!(m2_cause(&events), Some("Cache expired after 31 min idle"));
    }

    #[test]
    fn provider_without_documented_bounds_gets_no_label() {
        for gap in [6 * SECOND, 248 * MINUTE_MS] {
            let mut rows = warm_then_cold(gap);
            for row in &mut rows {
                row.provider = Some("openrouter".to_string());
            }
            let events = attribute(rows, None, Some("never"));
            assert_eq!(m2_cause(&events), Some(UNATTRIBUTED_CACHE_BUST_CAUSE));
        }
    }

    #[test]
    fn recorded_magic_context_causes_win_over_provider_side_labels() {
        // A fold Magic Context recorded on this request is its cause, even when
        // the gap alone would also have expired the cache.
        let events = attribute(
            warm_then_cold(248 * MINUTE_MS),
            Some(decision("execute", Some("pressure_refold"))),
            Some("never"),
        );
        assert_eq!(m2_cause(&events), Some("Compaction pressure"));
        let events = attribute(
            warm_then_cold(6 * MINUTE_MS),
            Some(decision("execute", Some("ttl_idle"))),
            Some("5m"),
        );
        assert_eq!(m2_cause(&events), Some("Idle cache refresh"));
        // Seconds after a warm read, a recorded fold is the fold, not a miss.
        let events = attribute(
            warm_then_cold(10 * SECOND),
            Some(decision("execute", None)),
            Some("5m"),
        );
        assert_eq!(
            m2_cause(&events),
            Some("Execute pass (reclaimed tool output)")
        );
        // A transform error recorded for the session wins too.
        let events = build_db_cache_events_with_attribution(
            warm_then_cold(10 * SECOND),
            true,
            Some(HashMap::new()),
            Some(HashSet::from([(Harness::Opencode, "s1".to_string())])),
            Some(HashMap::new()),
        );
        assert_eq!(m2_cause(&events), Some(MC_TRANSFORM_FAILED_OPEN_CAUSE));
    }

    #[test]
    fn warm_sequence_gets_no_label() {
        // Each request reads the previous prefix plus what it wrote: seconds
        // apart, after 30 min, and after 2 h (a setup that re-sends requests to
        // keep the provider cache alive can read warm after any gap). Stable
        // rows carry no cause, whatever the gap.
        let rows = vec![
            anthropic_step("m1", T0, 3, 682_000, 13_050),
            anthropic_step("m2", T0 + 4 * SECOND, 2, 695_050, 1_200),
            anthropic_step("m3", T0 + 9 * SECOND, 5, 696_250, 900),
            anthropic_step("m4", T0 + 30 * MINUTE_MS, 1, 697_150, 300),
            anthropic_step("m5", T0 + 150 * MINUTE_MS, 2, 697_450, 700),
        ];
        let events = attribute(rows, None, Some("never"));
        for event in &events[1..] {
            assert_eq!(event.severity, "stable", "{}", event.message_id);
            assert_eq!(event.cause, None, "{}", event.message_id);
        }
    }

    #[test]
    fn bust_the_meter_does_not_call_short_is_not_a_provider_miss() {
        // The cached read fell (retention 0.66, a bust), but Anthropic's meter
        // counts the uncached input too: 460k read + 236k input is not below
        // the 694,989 floor, so nothing says the provider dropped its cache.
        let rows = vec![
            anthropic_step("m1", T0, 3, 682_000, 13_050),
            anthropic_step("m2", T0 + 10 * SECOND, 236_000, 460_000, 0),
        ];
        let events = attribute(rows, None, Some("never"));
        assert_eq!(events[1].severity, "bust");
        assert_eq!(m2_cause(&events), Some(UNATTRIBUTED_CACHE_BUST_CAUSE));
    }

    #[test]
    fn fast_cold_read_with_a_shrunk_prompt_gets_no_provider_label() {
        // 10 s after a warm read the prompt shrank by 13,143 tokens (below the
        // 15k drop marker): the request changed, so the loss is not put on the
        // provider.
        let events = attribute(
            warm_then_cold_rewriting(10 * SECOND, 681_906),
            None,
            Some("never"),
        );
        assert_eq!(events[1].severity, "full_bust");
        assert!(!events[1].is_drop);
        assert_eq!(m2_cause(&events), Some(UNATTRIBUTED_CACHE_BUST_CAUSE));
        // A prompt total 55k smaller than the previous one is also marked as a
        // context drop (is_drop, 15k or more). The step still gets the single
        // Unattributed cause, never the provider-miss label next to the drop.
        let events = attribute(
            warm_then_cold_rewriting(10 * SECOND, 640_000),
            None,
            Some("never"),
        );
        assert!(events[1].is_drop);
        assert_eq!(m2_cause(&events), Some(UNATTRIBUTED_CACHE_BUST_CAUSE));
        // The shrink check uses the same floor as the short-read meter rule
        // (previous prompt total 695,053 minus max(64, 3) = 694,989): a prompt
        // total of exactly 694,989 did not shrink, one token less did.
        let events = attribute(
            warm_then_cold_rewriting(10 * SECOND, 694_985),
            None,
            Some("never"),
        );
        assert_eq!(m2_cause(&events), Some(PROVIDER_CACHE_MISS_CAUSE));
        let events = attribute(
            warm_then_cold_rewriting(10 * SECOND, 694_984),
            None,
            Some("never"),
        );
        assert_eq!(m2_cause(&events), Some(UNATTRIBUTED_CACHE_BUST_CAUSE));
    }

    #[test]
    fn meter_rule_matches_the_analyzer_floor() {
        let step = |input, read, write| DbCacheEvent {
            harness: Harness::Opencode,
            message_id: String::new(),
            session_id: String::new(),
            timestamp: 0,
            input_tokens: input,
            cache_read: read,
            cache_write: write,
            cache_reported: true,
            total_tokens: 0,
            hit_ratio: 0.0,
            severity: String::new(),
            cause: None,
            agent: None,
            finish: None,
            native_turn_id: None,
            turn_id: String::new(),
            is_turn_start: false,
            context_limit: 0,
            context_limit_estimated: false,
            is_drop: false,
            context_reduced_by_mc: true,
            drop_request_size: None,
            request_body_len: None,
            aggregate: false,
            cold_start: false,
            cache_write_reported: true,
            provider: None,
            model: None,
        };
        // Previous total 695,053 and epsilon max(64, 3) = 64, so a comparable
        // read below 694,989 is short.
        let previous = step(3, 682_000, 13_050);
        assert!(meter_reports_short_read(
            &previous,
            &step(4, 0, 681_906),
            true
        ));
        assert!(meter_reports_short_read(
            &previous,
            &step(0, 694_988, 0),
            true
        ));
        assert!(!meter_reports_short_read(
            &previous,
            &step(0, 694_989, 0),
            true
        ));
        // A larger previous uncached input widens the short-read allowance,
        // because epsilon is then that input (1,000), not 64.
        let previous = step(1_000, 600_000, 0);
        assert!(!meter_reports_short_read(
            &previous,
            &step(0, 600_000, 0),
            true
        ));
        assert!(meter_reports_short_read(
            &previous,
            &step(0, 599_999, 0),
            true
        ));
        // An implicit-prefix cache counts only the cached read.
        assert!(meter_reports_short_read(
            &previous,
            &step(50_000, 551_000, 0),
            false
        ));
        assert!(!meter_reports_short_read(
            &previous,
            &step(50_000, 551_000, 0),
            true
        ));
    }

    #[test]
    fn recorded_cache_ttl_parses_like_the_plugin() {
        assert_eq!(parse_recorded_cache_ttl_ms("5m"), Some(5 * MINUTE_MS));
        assert_eq!(parse_recorded_cache_ttl_ms(" 1h "), Some(60 * MINUTE_MS));
        assert_eq!(parse_recorded_cache_ttl_ms("30s"), Some(30 * SECOND));
        assert_eq!(parse_recorded_cache_ttl_ms("300000"), Some(5 * MINUTE_MS));
        for unknown in ["never", "NEVER", "", "5 m", "5d", "0m", "m"] {
            assert_eq!(parse_recorded_cache_ttl_ms(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn session_cache_ttl_loader_reads_session_meta() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session_meta (
                session_id TEXT NOT NULL,
                harness TEXT NOT NULL,
                cache_ttl TEXT
            );
            INSERT INTO session_meta (session_id, harness, cache_ttl) VALUES
                ('ses_known', 'opencode', '1h'),
                ('ses_converted', 'opencode', '5m'),
                ('ses_never', 'opencode', 'never'),
                ('ses_null', 'opencode', NULL);",
        )
        .unwrap();
        let keys = HashSet::from([
            (Harness::Opencode, "ses_known".to_string()),
            (Harness::Opencode2, "ses_converted".to_string()),
            (Harness::Opencode, "ses_never".to_string()),
            (Harness::Opencode, "ses_null".to_string()),
            (Harness::Pi, "ses_known".to_string()),
        ]);
        let ttls = load_session_cache_ttls_from_conn(&conn, &keys);
        assert_eq!(
            ttls,
            HashMap::from([
                (
                    (Harness::Opencode, "ses_known".to_string()),
                    "1h".to_string()
                ),
                (
                    (Harness::Opencode2, "ses_converted".to_string()),
                    "5m".to_string()
                ),
                (
                    (Harness::Opencode, "ses_never".to_string()),
                    "never".to_string()
                ),
            ])
        );
    }

    #[test]
    fn transform_failure_loader_requires_a_recorded_error() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session_meta (
                session_id TEXT NOT NULL,
                harness TEXT NOT NULL,
                last_transform_error TEXT
            );
            INSERT INTO session_meta (session_id, harness, last_transform_error) VALUES
                ('s1', 'opencode', 'transform failed'),
                ('s2', 'opencode', ''),
                ('s3', 'opencode', '   ');",
        )
        .unwrap();
        let keys = HashSet::from([
            (Harness::Opencode, "s1".to_string()),
            (Harness::Opencode, "s2".to_string()),
            (Harness::Opencode, "s3".to_string()),
        ]);

        let failures = load_transform_failure_sessions_from_conn(&conn, &keys);

        assert_eq!(
            failures,
            HashSet::from([(Harness::Opencode, "s1".to_string())])
        );
    }

    #[test]
    fn missing_transform_decisions_table_is_graceful() {
        let conn = Connection::open_in_memory().unwrap();
        let keys = HashSet::from([(Harness::Opencode, "s1".to_string())]);
        let decisions = load_transform_decision_causes_from_conn(&conn, &keys);
        assert!(decisions.is_empty());
    }

    fn context_limit_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session_meta (
                session_id TEXT NOT NULL,
                harness TEXT NOT NULL,
                last_usage_context_limit INTEGER
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn context_limit_resolver_matches_same_harness_row() {
        let conn = context_limit_conn();
        conn.execute(
            "INSERT INTO session_meta (session_id, harness, last_usage_context_limit)
             VALUES ('s-pi', 'pi', 200000)",
            [],
        )
        .unwrap();
        let keys = HashSet::from([(Harness::Pi, "s-pi".to_string())]);

        let limits = resolve_session_context_limits_from_conn(&conn, &keys);

        assert_eq!(
            limits,
            HashMap::from([((Harness::Pi, "s-pi".to_string()), 200_000)])
        );
    }

    #[test]
    fn context_limit_resolver_matches_opencode_row_for_opencode2_session() {
        // OpenCode 2 conversion keeps the session id, so the timeline can list
        // the session under `opencode2` while the plugin recorded its limit
        // under `opencode`. The resolver must still find it, otherwise the
        // chart auto-scales to the session's own max prompt.
        let conn = context_limit_conn();
        conn.execute(
            "INSERT INTO session_meta (session_id, harness, last_usage_context_limit)
             VALUES ('ses_1', 'opencode', 917504)",
            [],
        )
        .unwrap();
        let keys = HashSet::from([(Harness::Opencode2, "ses_1".to_string())]);

        let limits = resolve_session_context_limits_from_conn(&conn, &keys);

        assert_eq!(
            limits,
            HashMap::from([((Harness::Opencode2, "ses_1".to_string()), 917_504)]),
            "opencode2 timeline session must inherit the limit recorded under opencode"
        );
    }

    #[test]
    fn context_limit_resolver_prefers_exact_harness_on_shared_id() {
        let conn = context_limit_conn();
        conn.execute_batch(
            "INSERT INTO session_meta (session_id, harness, last_usage_context_limit) VALUES
                ('ses_1', 'opencode', 917504),
                ('ses_1', 'opencode2', 786432);",
        )
        .unwrap();
        let keys = HashSet::from([(Harness::Opencode2, "ses_1".to_string())]);

        let limits = resolve_session_context_limits_from_conn(&conn, &keys);

        assert_eq!(
            limits,
            HashMap::from([((Harness::Opencode2, "ses_1".to_string()), 786_432)]),
            "an exact opencode2 row wins over the opencode row for the same id"
        );
    }

    #[test]
    fn context_limit_resolver_does_not_alias_across_harness_families() {
        // OpenCode ids and Pi ids have different shapes, so a Pi timeline
        // session must never inherit a limit recorded for an OpenCode row
        // that happens to share the id string.
        let conn = context_limit_conn();
        conn.execute(
            "INSERT INTO session_meta (session_id, harness, last_usage_context_limit)
             VALUES ('shared', 'opencode', 917504)",
            [],
        )
        .unwrap();
        let keys = HashSet::from([(Harness::Pi, "shared".to_string())]);

        let limits = resolve_session_context_limits_from_conn(&conn, &keys);

        assert!(limits.is_empty());
    }

    fn transform_decision_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE transform_decisions (
                session_id TEXT NOT NULL,
                harness TEXT NOT NULL,
                message_id TEXT NOT NULL,
                decision TEXT NOT NULL,
                materialize_reason TEXT,
                emergency INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn transform_decision_loader_matches_opencode_row_for_opencode2_session() {
        let conn = transform_decision_conn();
        conn.execute(
            "INSERT INTO transform_decisions
             (session_id, harness, message_id, decision, materialize_reason, emergency)
             VALUES ('ses_1', 'opencode', 'm1', 'compact', 'budget', 0)",
            [],
        )
        .unwrap();
        let keys = HashSet::from([(Harness::Opencode2, "ses_1".to_string())]);

        let decisions = load_transform_decision_causes_from_conn(&conn, &keys);

        let cause = decisions
            .get(&(Harness::Opencode2, "ses_1".to_string(), "m1".to_string()))
            .expect("opencode2 session must see the decision recorded under opencode");
        assert_eq!(cause.decision, "compact");
    }

    #[test]
    fn transform_failure_loader_matches_opencode_row_for_opencode2_session() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session_meta (
                session_id TEXT NOT NULL,
                harness TEXT NOT NULL,
                last_transform_error TEXT
            );
            INSERT INTO session_meta (session_id, harness, last_transform_error)
            VALUES ('ses_1', 'opencode', 'transform failed');",
        )
        .unwrap();
        let keys = HashSet::from([(Harness::Opencode2, "ses_1".to_string())]);

        let failures = load_transform_failure_sessions_from_conn(&conn, &keys);

        assert_eq!(
            failures,
            HashSet::from([(Harness::Opencode2, "ses_1".to_string())]),
            "opencode2 session must see the failure recorded under opencode"
        );
    }

    #[test]
    fn prompt_shrink_marks_drop() {
        // m1: large prompt (~250k). m2: prompt drops by >15k → MC reclaim → is_drop.
        // m3: prompt grows again → not a drop.
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                2,
                250_000,
                1_000,
                251_500,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                2,
                150_000,
                500,
                151_000,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m3",
                "s1",
                300,
                2,
                151_000,
                400,
                152_000,
                Some("stop"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert!(
            !events[0].is_drop,
            "first step has no previous to drop from"
        );
        assert!(events[1].is_drop, "prompt shrank ~100k → drop");
        assert!(!events[2].is_drop, "prompt grew → not a drop");
    }

    #[test]
    fn session_with_no_cache_reporting_is_unknown() {
        // A provider that never reports cache_read (e.g. ollama-cloud) must not
        // be classified as a string of busts — every row is UNKNOWN.
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                60_000,
                0,
                0,
                60_500,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                80_000,
                0,
                0,
                80_500,
                Some("stop"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events[0].severity, "unknown");
        assert_eq!(events[1].severity, "unknown");
    }

    #[test]
    fn non_anthropic_growth_uses_input_only() {
        // Without a reported cache write, generated output is not counted as
        // next-step cached input; measured traces show cache growth comes from
        // previously uncached input.
        let rows = vec![
            raw(
                Harness::Opencode,
                "m1",
                "s1",
                100,
                2_000,
                100_000,
                0,
                102_500,
                Some("tool-calls"),
            ),
            raw(
                Harness::Opencode,
                "m2",
                "s1",
                200,
                1_000,
                102_000,
                0,
                103_200,
                Some("tool-calls"),
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events[1].severity, "stable");
    }

    #[test]
    fn broca_input_only_retention_clears_output_sensitive_warnings() {
        let steps = [
            (5726, 0, 205),
            (559, 5632, 177),
            (6012, 5632, 349),
            (5141, 10752, 345),
            (10485, 14848, 448),
            (1956, 25088, 455),
            (3053, 26112, 825),
            (2650, 28160, 3053),
        ];
        let rows = steps
            .iter()
            .enumerate()
            .map(|(index, &(input, read, output))| {
                raw(
                    Harness::Broca,
                    &format!("step{}", index + 1),
                    "broca-sequence",
                    (index as i64 + 1) * 100,
                    input,
                    read,
                    0,
                    input + read + output,
                    Some("tool-calls"),
                )
            })
            .collect();
        let events = build_db_cache_events(rows, false);
        assert_eq!(
            events
                .iter()
                .map(|event| event.severity.as_str())
                .collect::<Vec<_>>(),
            ["stable", "stable", "warning", "warning", "warning", "stable", "stable", "stable"]
        );
    }

    #[test]
    fn pi_stop_reason_extracted_as_finish() {
        // build_db_cache_events is harness-agnostic for grouping;
        // just verify Pi rows with stop_reason are processed correctly.
        let rows = vec![
            raw(
                Harness::Pi,
                "p1",
                "s1",
                100,
                10,
                80,
                10,
                100,
                Some("tool-calls"),
            ),
            raw(Harness::Pi, "p2", "s1", 200, 10, 80, 10, 100, Some("stop")),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events.len(), 2);
        assert!(events[0].is_turn_start);
        assert!(!events[1].is_turn_start);
        assert_eq!(events[1].turn_id, "p1");
    }

    #[test]
    fn codex_no_write_variant_uses_read_ratio() {
        let rows = vec![
            raw(
                Harness::Codex,
                "c1",
                "codex-session",
                100,
                1_000,
                0,
                0,
                1_100,
                None,
            ),
            raw(
                Harness::Codex,
                "c2",
                "codex-session",
                200,
                150,
                850,
                0,
                1_050,
                None,
            ),
            raw(
                Harness::Codex,
                "c3",
                "codex-session",
                300,
                500,
                500,
                0,
                1_050,
                None,
            ),
        ];
        let events = build_db_cache_events(rows, false);
        assert_eq!(events[0].severity, "stable");
        assert_eq!(events[1].severity, "warning");
        assert!((events[1].hit_ratio - 0.85).abs() < f64::EPSILON);
        assert_eq!(events[2].severity, "bust");
        assert!((events[2].hit_ratio - 0.5).abs() < f64::EPSILON);
        assert_eq!(events[2].cache_write, 0);
    }
}

#[cfg(test)]
mod managed_cache_tests {
    use super::*;

    #[test]
    fn managed_detection_matches_exact_and_composite_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "CREATE TABLE mc_cache_state (session_id TEXT PRIMARY KEY)",
                [],
            )
            .unwrap();
            // Composite managed keys store the wire session id first, followed by
            // U+241F and subagent/epoch parts. Matching by this prefix folds those
            // rows back onto the visible Claude Code session.
            conn.execute(
                "INSERT INTO mc_cache_state (session_id) VALUES (?1), (?2), (?3), (?4), (?5)",
                params![
                    "cc-exact",
                    "cc-composite␟agent␟1",
                    "cc-other-suffix",
                    "codex-exact",
                    "broca-with-state",
                ],
            )
            .unwrap();
        }

        let keys = HashSet::from([
            (Harness::ClaudeCode, "cc-exact".to_string()),
            (Harness::ClaudeCode, "cc-composite".to_string()),
            (Harness::ClaudeCode, "cc-other".to_string()),
            (Harness::Codex, "codex-exact".to_string()),
            (Harness::Opencode, "oc-session".to_string()),
            (Harness::Broca, "broca-with-state".to_string()),
            (Harness::Broca, "broca-without-state".to_string()),
        ]);
        let managed = load_mc_state_sessions_from_path(&path, &keys);
        assert!(managed.contains(&(Harness::ClaudeCode, "cc-exact".to_string())));
        assert!(managed.contains(&(Harness::ClaudeCode, "cc-composite".to_string())));
        assert!(!managed.contains(&(Harness::ClaudeCode, "cc-other".to_string())));
        assert!(managed.contains(&(Harness::Codex, "codex-exact".to_string())));
        assert!(!managed.contains(&(Harness::Opencode, "oc-session".to_string())));
        // Broca sessions are detected the same way. The Cache list shows every
        // Broca session regardless, but only one with state counts as having
        // its context managed by Magic Context.
        assert!(managed.contains(&(Harness::Broca, "broca-with-state".to_string())));
        assert!(!managed.contains(&(Harness::Broca, "broca-without-state".to_string())));
        for id in ["broca-with-state", "broca-without-state"] {
            assert!(is_managed_cache_session(Harness::Broca, id, &managed));
        }
        assert!(session_context_reduced_by_mc(
            Harness::Broca,
            "broca-with-state",
            &managed
        ));
        assert!(!session_context_reduced_by_mc(
            Harness::Broca,
            "broca-without-state",
            &managed
        ));
        assert!(session_context_reduced_by_mc(
            Harness::Opencode,
            "oc-session",
            &managed
        ));
    }

    #[test]
    fn managed_detection_absent_store_degrades_to_unmanaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-store.db");
        let keys = HashSet::from([(Harness::ClaudeCode, "cc-session".to_string())]);
        assert!(load_mc_state_sessions_from_path(&path, &keys).is_empty());
    }
}

#[cfg(test)]
mod get_session_cache_events_by_turn_count_tests {
    use super::*;

    fn event(
        message_id: &str,
        session_id: &str,
        timestamp: i64,
        is_turn_start: bool,
    ) -> DbCacheEvent {
        DbCacheEvent {
            harness: Harness::Opencode,
            message_id: message_id.to_string(),
            session_id: session_id.to_string(),
            timestamp,
            input_tokens: 10,
            cache_read: 80,
            cache_write: 10,
            cache_reported: true,
            total_tokens: 100,
            hit_ratio: 0.8,
            severity: "stable".to_string(),
            cause: None,
            agent: None,
            finish: Some("stop".to_string()),
            native_turn_id: None,
            turn_id: String::new(),
            is_turn_start,
            context_limit: 0,
            context_limit_estimated: false,
            is_drop: false,
            context_reduced_by_mc: true,
            drop_request_size: None,
            request_body_len: None,
            aggregate: false,
            cold_start: false,
            cache_write_reported: true,
            provider: None,
            model: None,
        }
    }

    #[test]
    fn empty_session_returns_empty() {
        let result = trim_events_to_turns(Vec::new(), 3);
        assert!(result.is_empty());
    }

    #[test]
    fn fewer_turns_than_target_returns_all() {
        // 2 turns, target=10 → all events returned
        let events = vec![
            event("m1", "s1", 100, true),
            event("m2", "s1", 200, false),
            event("m3", "s1", 300, true),
            event("m4", "s1", 400, false),
        ];
        let result = trim_events_to_turns(events.clone(), 10);
        assert_eq!(result.len(), 4);
        assert_eq!(result[0].message_id, "m1");
        assert_eq!(result[3].message_id, "m4");
    }

    #[test]
    fn trims_oldest_turns_when_over_target() {
        // 5 turns, target=3 → keep last 3 turns (turns 3-5 = m5-m12)
        let events = vec![
            event("m1", "s1", 100, true),    // turn 1 start
            event("m2", "s1", 200, false),   // turn 1 cont
            event("m3", "s1", 300, true),    // turn 2 start
            event("m4", "s1", 400, false),   // turn 2 cont
            event("m5", "s1", 500, true),    // turn 3 start
            event("m6", "s1", 600, false),   // turn 3 cont
            event("m7", "s1", 700, true),    // turn 4 start
            event("m8", "s1", 800, false),   // turn 4 cont
            event("m9", "s1", 900, true),    // turn 5 start
            event("m10", "s1", 1000, false), // turn 5 cont
            event("m11", "s1", 1100, false), // turn 5 cont
            event("m12", "s1", 1200, false), // turn 5 cont
        ];
        let result = trim_events_to_turns(events, 3);
        assert_eq!(result.len(), 8); // m5-m12
        assert_eq!(result[0].message_id, "m5");
        assert_eq!(result[7].message_id, "m12");
        // Verify turn starts in the trimmed result
        assert!(result[0].is_turn_start); // m5 (turn 3 start)
        assert!(!result[1].is_turn_start); // m6
        assert!(result[2].is_turn_start); // m7 (turn 4 start)
        assert!(!result[3].is_turn_start); // m8
        assert!(result[4].is_turn_start); // m9 (turn 5 start)
    }

    #[test]
    fn exact_target_turns_returns_all() {
        // 3 turns, target=3 → all events returned
        let events = vec![
            event("m1", "s1", 100, true),
            event("m2", "s1", 200, false),
            event("m3", "s1", 300, true),
            event("m4", "s1", 400, false),
            event("m5", "s1", 500, true),
            event("m6", "s1", 600, false),
        ];
        let result = trim_events_to_turns(events.clone(), 3);
        assert_eq!(result.len(), 6);
    }

    #[test]
    fn one_long_turn_returns_all() {
        // 50 events all in one turn, target=5 → all 50 returned as one turn
        let events: Vec<DbCacheEvent> = (0..50)
            .map(|i| event(&format!("m{i}"), "s1", 100 + i as i64 * 10, i == 0))
            .collect();
        let result = trim_events_to_turns(events.clone(), 5);
        assert_eq!(result.len(), 50);
        // Only the first event should be a turn start
        assert!(result[0].is_turn_start);
        for e in result.iter().skip(1) {
            assert!(!e.is_turn_start);
        }
    }

    #[test]
    fn single_turn_target_one_returns_all() {
        let events = vec![
            event("m1", "s1", 100, true),
            event("m2", "s1", 200, false),
            event("m3", "s1", 300, false),
        ];
        let result = trim_events_to_turns(events.clone(), 1);
        assert_eq!(result.len(), 3);
        assert!(result[0].is_turn_start);
    }

    #[test]
    fn target_zero_returns_empty() {
        let events = vec![event("m1", "s1", 100, true), event("m2", "s1", 200, false)];
        let result = trim_events_to_turns(events, 0);
        assert!(result.is_empty());
    }
}

#[cfg(test)]
mod memory_project_filter_tests {
    //! Issue #87: the dashboard Memories tab project filter returned zero
    //! results when any project was selected because the frontend sent the
    //! resolved project *identity* (`git:<hash>` / `dir:<md5-12>`) while
    //! `get_memories` / `get_memory_stats` filtered with `project_path = ?`
    //! against raw filesystem paths stored in the `memories` table.
    //!
    //! These tests cover the helper that maps identity-shaped stored paths and
    //! legacy raw paths to the values that should be queried, plus the end-to-end
    //! identity-filter behavior of `get_memories` and `get_memory_stats`.
    use super::*;
    use rusqlite::Connection;

    /// Build a minimal in-memory Magic Context-shaped DB with just enough of
    /// the `memories` + `memory_embeddings` + `memories_fts` surface that
    /// `get_memories` and `get_memory_stats` can run end-to-end.
    fn make_memory_db() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                project_path TEXT NOT NULL,
                category TEXT NOT NULL,
                content TEXT NOT NULL,
                normalized_hash TEXT,
                source_session_id TEXT,
                source_type TEXT,
                seen_count INTEGER DEFAULT 1,
                retrieval_count INTEGER DEFAULT 0,
                first_seen_at INTEGER,
                created_at INTEGER,
                updated_at INTEGER,
                last_seen_at INTEGER,
                last_retrieved_at INTEGER,
                status TEXT NOT NULL DEFAULT 'active',
                expires_at INTEGER,
                verification_status TEXT,
                verified_at INTEGER,
                superseded_by_memory_id INTEGER,
                merged_from TEXT,
                metadata_json TEXT
            );
            CREATE TABLE memory_embeddings (
                memory_id INTEGER PRIMARY KEY REFERENCES memories(id) ON DELETE CASCADE,
                vector BLOB NOT NULL,
                model_id TEXT
            );
            CREATE VIRTUAL TABLE memories_fts USING fts5(
                content, category, content='memories', content_rowid='id'
            );",
        )
        .expect("create memory schema");
        conn
    }

    fn insert_memory(conn: &Connection, project_path: &str, category: &str, status: &str) -> i64 {
        // `map_memory_row` expects every non-Option Memory field to be
        // present and well-typed, so the test inserts must populate them:
        // normalized_hash, source_type, seen_count, retrieval_count,
        // first_seen_at, last_seen_at, verification_status. Nullable
        // columns (source_session_id, expires_at, etc.) are intentionally
        // left default-NULL.
        let content = format!("memory in {project_path} / {category}");
        let normalized_hash = format!(
            "{:x}",
            md5::compute(format!("{project_path}|{category}|{content}").as_bytes())
        );
        conn.execute(
            "INSERT INTO memories
                (project_path, category, content, normalized_hash,
                 source_type, seen_count, retrieval_count,
                 first_seen_at, last_seen_at, verification_status,
                 status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4,
                     'historian', 1, 0,
                     1000, 1000, 'unverified',
                     ?5, 1000, 1000)",
            (project_path, category, content, normalized_hash, status),
        )
        .expect("insert memory");
        conn.last_insert_rowid()
    }

    /// Raw legacy paths degrade to a deterministic `dir:<md5-12>` identity.
    fn stable_dir_identity(path: &str) -> String {
        normalize_stored_project_path(path)
    }

    #[test]
    fn resolve_paths_returns_all_paths_sharing_identity() {
        // A legacy raw path and its deterministic fallback identity must refer
        // to the same stored memory rows.
        let conn = make_memory_db();

        // Two distinct memories under the same project_path (the realistic
        // case where one path accumulates many memories over time).
        insert_memory(
            &conn,
            "/tmp/test-proj-1",
            "ARCHITECTURE_DECISIONS",
            "active",
        );
        insert_memory(&conn, "/tmp/test-proj-1", "CONSTRAINTS", "active");

        // A memory under a different path that must NOT be returned when we
        // filter by the first path's identity.
        insert_memory(
            &conn,
            "/tmp/test-proj-2",
            "ARCHITECTURE_DECISIONS",
            "active",
        );

        let identity = stable_dir_identity("/tmp/test-proj-1");
        let paths = resolve_paths_for_memory_filter(&conn, &identity).expect("resolve paths");

        assert_eq!(
            paths,
            vec!["/tmp/test-proj-1".to_string()],
            "expected exactly the matching project_path, got {paths:?}"
        );
    }

    #[test]
    fn resolve_paths_falls_back_to_raw_value_when_no_match() {
        // Backward compatibility: older dashboard builds (or external
        // callers) might send a raw path. If no stored memories resolve to
        // it as an identity, we fall back to filtering by that single value
        // — matching pre-fix behavior so legacy clients still work.
        let conn = make_memory_db();
        insert_memory(&conn, "/tmp/somewhere", "X", "active");

        let paths = resolve_paths_for_memory_filter(&conn, "/tmp/legacy-raw-path-filter")
            .expect("resolve paths");

        assert_eq!(paths, vec!["/tmp/legacy-raw-path-filter".to_string()]);
    }

    #[test]
    fn resolve_paths_empty_db_returns_filter_as_fallback() {
        // Empty memories table: no stored rows can resolve. We still return
        // the filter value so the resulting query produces an empty result
        // set deterministically instead of erroring.
        let conn = make_memory_db();
        let paths = resolve_paths_for_memory_filter(&conn, "git:abc123").expect("resolve paths");
        assert_eq!(paths, vec!["git:abc123".to_string()]);
    }

    #[test]
    fn build_in_placeholders_renders_correct_indices() {
        // Sanity check the helper used to inject IN clauses into queries
        // that mix path params with status/category/limit/offset params.
        assert_eq!(build_in_placeholders(0, 1), "");
        assert_eq!(build_in_placeholders(1, 1), "?1");
        assert_eq!(build_in_placeholders(3, 1), "?1, ?2, ?3");
        assert_eq!(build_in_placeholders(2, 5), "?5, ?6");
    }

    #[test]
    fn get_memories_with_identity_filter_returns_matching_rows() {
        // End-to-end: send a `git:`/`dir:`-style identity to get_memories
        // and verify rows are returned. Pre-fix this returned zero.
        let conn = make_memory_db();
        insert_memory(&conn, "/tmp/issue87-a", "ARCHITECTURE_DECISIONS", "active");
        insert_memory(&conn, "/tmp/issue87-a", "CONSTRAINTS", "active");
        insert_memory(&conn, "/tmp/issue87-b", "ARCHITECTURE_DECISIONS", "active");

        let identity = stable_dir_identity("/tmp/issue87-a");
        let rows = get_memories(&conn, Some(&identity), None, None, None, None, 100, 0)
            .expect("get_memories");

        assert_eq!(rows.len(), 2, "expected both memories under /tmp/issue87-a");
        for row in &rows {
            assert_eq!(row.project_path, "/tmp/issue87-a");
        }
    }

    #[test]
    fn get_memories_degrades_on_pre_v44_schema_without_classify_columns() {
        // make_memory_db() is a PRE-v44 schema (no importance/scope/shareable).
        // The dashboard never migrates, so get_memories must still work and
        // return literal defaults rather than erroring on the missing columns.
        let conn = make_memory_db();
        assert!(!memories_has_classify_columns(&conn));
        insert_memory(&conn, "/tmp/pre-v44", "CONSTRAINTS", "active");

        let rows = get_memories(&conn, None, None, None, None, None, 100, 0)
            .expect("get_memories must not error on a pre-v44 schema");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].importance, 50);
        assert_eq!(rows[0].scope, "project");
        assert!(!rows[0].shareable);
    }

    #[test]
    fn get_memories_degrades_without_memory_embeddings_table() {
        // A pre-vN / never-initialized DB may have `memories` but no
        // `memory_embeddings` table (the read-only dashboard never creates it).
        // get_memories and the stats path must report no embeddings rather than
        // erroring on the missing table.
        let conn = make_memory_db();
        conn.execute_batch("DROP TABLE memory_embeddings;")
            .expect("drop memory_embeddings");
        assert!(!table_exists(&conn, "memory_embeddings"));
        insert_memory(&conn, "/tmp/no-emb", "CONSTRAINTS", "active");

        let rows = get_memories(&conn, None, None, None, None, None, 100, 0)
            .expect("get_memories must not error when memory_embeddings is absent");
        assert_eq!(rows.len(), 1);
        assert!(
            !rows[0].has_embedding,
            "no embeddings table → has_embedding=false"
        );

        let stats = get_memory_stats(&conn, None, None).expect("stats must not error");
        assert_eq!(stats.with_embeddings, 0);
    }

    #[test]
    fn get_memories_reads_classify_columns_on_v44_schema() {
        let conn = make_memory_db();
        conn.execute_batch(
            "ALTER TABLE memories ADD COLUMN importance INTEGER NOT NULL DEFAULT 50;
             ALTER TABLE memories ADD COLUMN scope TEXT NOT NULL DEFAULT 'project';
             ALTER TABLE memories ADD COLUMN shareable INTEGER NOT NULL DEFAULT 0;",
        )
        .expect("add v44 columns");
        assert!(memories_has_classify_columns(&conn));
        let id = insert_memory(&conn, "/tmp/v44", "ARCHITECTURE", "active");
        conn.execute(
            "UPDATE memories SET importance = 88, scope = 'ecosystem', shareable = 1 WHERE id = ?1",
            [id],
        )
        .expect("set classify values");

        let rows = get_memories(&conn, None, None, None, None, None, 100, 0).expect("get_memories");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].importance, 88);
        assert_eq!(rows[0].scope, "ecosystem");
        assert!(rows[0].shareable);
    }

    #[test]
    fn get_memory_stats_with_identity_filter_returns_matching_counts() {
        // End-to-end: stats must also resolve identity → paths. Pre-fix the
        // total/active/permanent/archived/categories counts were all zero
        // whenever a project was selected from the frontend dropdown.
        let conn = make_memory_db();
        insert_memory(
            &conn,
            "/tmp/issue87-stats",
            "ARCHITECTURE_DECISIONS",
            "active",
        );
        insert_memory(&conn, "/tmp/issue87-stats", "CONSTRAINTS", "active");
        insert_memory(&conn, "/tmp/issue87-stats", "USER_DIRECTIVES", "archived");
        insert_memory(
            &conn,
            "/tmp/issue87-other",
            "ARCHITECTURE_DECISIONS",
            "active",
        );

        let identity = stable_dir_identity("/tmp/issue87-stats");
        let stats = get_memory_stats(&conn, Some(&identity), None).expect("get_memory_stats");

        assert_eq!(stats.total, 3);
        assert_eq!(stats.active, 2);
        assert_eq!(stats.archived, 1);
        assert_eq!(stats.permanent, 0);
        // Categories should list both active categories (archived excluded).
        let cat_names: Vec<&str> = stats
            .categories
            .iter()
            .map(|c| c.category.as_str())
            .collect();
        assert!(cat_names.contains(&"ARCHITECTURE_DECISIONS"));
        assert!(cat_names.contains(&"CONSTRAINTS"));
        assert!(!cat_names.contains(&"USER_DIRECTIVES")); // archived
    }

    #[test]
    fn get_memories_without_filter_returns_all() {
        // No regression for the unfiltered path.
        let conn = make_memory_db();
        insert_memory(&conn, "/tmp/a", "X", "active");
        insert_memory(&conn, "/tmp/b", "Y", "active");

        let rows = get_memories(&conn, None, None, None, None, None, 100, 0).expect("get_memories");
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn get_memory_stats_without_filter_counts_everything() {
        let conn = make_memory_db();
        insert_memory(&conn, "/tmp/a", "X", "active");
        insert_memory(&conn, "/tmp/b", "Y", "permanent");
        insert_memory(&conn, "/tmp/c", "Z", "archived");

        let stats = get_memory_stats(&conn, None, None).expect("get_memory_stats");
        assert_eq!(stats.total, 3);
        assert_eq!(stats.active, 1);
        assert_eq!(stats.permanent, 1);
        assert_eq!(stats.archived, 1);
    }

    #[test]
    fn get_memory_stats_filter_resolving_to_zero_paths_does_not_crash() {
        // A requested filter that resolves to NO paths (e.g. an empty workspace,
        // or an identity with no memories) must report zero stats — not emit
        // `m.project_path IN ()` and crash the whole stats query. The
        // with_embeddings branch previously rebuilt the IN-list from an empty
        // resolved_paths instead of honoring the `0 = 1` empty-filter sentinel.
        let conn = make_memory_db();
        insert_memory(&conn, "/tmp/has-mem", "X", "active");
        // An embedding row exists so the with_embeddings branch actually runs.
        conn.execute(
            "INSERT INTO memory_embeddings (memory_id, vector, model_id) VALUES (1, X'00', 'm')",
            [],
        )
        .expect("insert embedding");

        let stats = get_memory_stats(&conn, Some("git:does-not-exist"), None)
            .expect("stats must not crash on an empty-resolved filter");
        assert_eq!(stats.total, 0);
        assert_eq!(stats.with_embeddings, 0);
        assert!(stats.categories.is_empty());
    }

    fn insert_paged_memory(
        conn: &Connection,
        project_path: &str,
        category: &str,
        status: &str,
        content: &str,
        updated_at: i64,
    ) -> i64 {
        conn.execute(
            "INSERT INTO memories
                (project_path, category, content, normalized_hash,
                 source_type, seen_count, retrieval_count,
                 first_seen_at, last_seen_at, verification_status,
                 status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4,
                     'historian', 1, 0,
                     1000, 1000, 'unverified',
                     ?5, ?6, ?6)",
            (
                project_path,
                category,
                content,
                format!("{:x}", md5::compute(content)),
                status,
                updated_at,
            ),
        )
        .expect("insert paged memory");
        let id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO memories_fts(rowid, content, category) VALUES (?1, ?2, ?3)",
            (id, content, category),
        )
        .expect("index paged memory");
        id
    }

    #[test]
    fn category_counts_cover_every_row_past_the_first_page() {
        // A category larger than one list page must report its full count, and
        // the same filter must return the row past that page. Archived rows are
        // omitted from the default totals and from that page.
        let conn = make_memory_db();
        // updated_at descends, so the first page is the 200 newest rows and
        // offset 200 is the oldest active row.
        let mut oldest_active = 0;
        for index in 0..201 {
            let id = insert_paged_memory(
                &conn,
                "/tmp/big",
                "ARCHITECTURE",
                "active",
                &format!("architecture row {index}"),
                index,
            );
            if index == 0 {
                oldest_active = id;
            }
        }
        for index in 0..5 {
            insert_paged_memory(
                &conn,
                "/tmp/big",
                "ARCHITECTURE",
                "archived",
                &format!("archived architecture {index}"),
                1_000 + index,
            );
        }
        insert_paged_memory(
            &conn,
            "/tmp/big",
            "CONSTRAINTS",
            "active",
            "constraint row",
            2_000,
        );
        insert_paged_memory(
            &conn,
            "/tmp/other",
            "ARCHITECTURE",
            "active",
            "other project",
            3_000,
        );

        let identity = stable_dir_identity("/tmp/big");
        let stats = get_memory_stats_scoped(
            &conn,
            MemoryStatsScope {
                project: Some(&identity),
                workspace_id: None,
                status: None,
                search: None,
                include_archived: false,
            },
        )
        .expect("stats");
        let architecture = stats
            .categories
            .iter()
            .find(|row| row.category == "ARCHITECTURE")
            .expect("architecture count");
        assert_eq!(architecture.count, 201);
        let constraints = stats
            .categories
            .iter()
            .find(|row| row.category == "CONSTRAINTS")
            .expect("constraints count");
        assert_eq!(constraints.count, 1);

        let page = get_memories_filtered(
            &conn,
            Some(&identity),
            None,
            None,
            Some("ARCHITECTURE"),
            None,
            true,
            200,
            200,
        )
        .expect("page past the first 200");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, oldest_active);

        let archived = get_memory_stats_scoped(
            &conn,
            MemoryStatsScope {
                project: Some(&identity),
                workspace_id: None,
                status: Some("archived"),
                search: None,
                include_archived: false,
            },
        )
        .expect("archived stats");
        assert_eq!(archived.categories.len(), 1);
        assert_eq!(archived.categories[0].count, 5);

        let searched = get_memory_stats_scoped(
            &conn,
            MemoryStatsScope {
                project: Some(&identity),
                workspace_id: None,
                status: None,
                search: Some("constraint row"),
                include_archived: false,
            },
        )
        .expect("search stats");
        assert_eq!(searched.categories.len(), 1);
        assert_eq!(searched.categories[0].category, "CONSTRAINTS");
        assert_eq!(searched.categories[0].count, 1);
        let searched_rows = get_memories_filtered(
            &conn,
            Some(&identity),
            None,
            None,
            None,
            Some("constraint row"),
            true,
            50,
            0,
        )
        .expect("search list");
        assert_eq!(searched_rows.len(), 1);
    }

    #[test]
    fn get_projects_degrades_on_pre_dreamer_v2_schema() {
        // The dashboard opens DBs read-only and never migrates, so a DB older
        // than the Dreamer V2 schema has no task_schedule_state / dream_runs.
        // get_projects must still return memory-derived projects, not throw
        // "no such table".
        let conn = make_memory_db();
        insert_memory(&conn, "/tmp/proj-a", "X", "active");

        let projects = get_projects(&conn).expect("get_projects must degrade, not throw");
        assert!(
            projects
                .iter()
                .any(|p| p.identity == stable_dir_identity("/tmp/proj-a")),
            "memory-derived project must still appear"
        );
    }

    #[test]
    fn get_dream_state_degrades_on_pre_dreamer_v2_schema() {
        let conn = make_memory_db();
        let state = get_dream_state(&conn).expect("get_dream_state must degrade, not throw");
        assert!(state.is_empty());
    }

    /// Regression: `enumerate_memory_projects` returned rows whose
    /// `display_name` was the raw identity (for example `git:abc…`) because
    /// memory `project_path` values were passed into a function that expected
    /// filesystem paths. When no project matched that stored path, the row that
    /// `enumerate_memory_projects` fell back to used the raw identity string as
    /// both `primary_path` and `display_name`.
    ///
    /// Fix: filter the full enumerated project list by identity instead of by
    /// path string. Identity-shaped memory values map to themselves, and raw
    /// filesystem paths map to deterministic directory fallbacks.
    #[test]
    fn enumerate_memory_projects_with_identity_memories_does_not_leak_identity_as_name() {
        // Simulate memories whose stored project path is already the resolved
        // project identity.
        let conn = make_memory_db();
        insert_memory(&conn, "git:abc1234567890abcdef", "CONSTRAINTS", "active");
        insert_memory(
            &conn,
            "git:abc1234567890abcdef",
            "ARCHITECTURE_DECISIONS",
            "active",
        );
        insert_memory(
            &conn,
            "dir:fedcba0987654321fedcba0987654321fedcba0987654321fedcba0987654321",
            "USER_DIRECTIVES",
            "active",
        );

        let rows = enumerate_memory_projects(&conn).expect("enumerate");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].identity,
            "dir:fedcba0987654321fedcba0987654321fedcba0987654321fedcba0987654321"
        );
        assert_eq!(rows[0].display_name, "dir:fedcba0987…");
        assert_eq!(rows[1].identity, "git:abc1234567890abcdef");
        assert_eq!(rows[1].display_name, "git:abc1234567…");
    }

    #[test]
    fn enumerate_memory_projects_with_only_archived_memories_returns_empty() {
        // `enumerate_memory_projects` filters memories by `status = 'active'`.
        // A project whose only memories are archived should not appear in the
        // picker at all. (This was already the behavior before the fix; we
        // pin it so the new identity-filtering path doesn't accidentally
        // surface archived-only projects.)
        let conn = make_memory_db();
        insert_memory(&conn, "/tmp/archived-only", "X", "archived");
        let rows = enumerate_memory_projects(&conn).expect("enumerate");
        assert!(rows.is_empty(), "archived-only project leaked: {rows:?}");
    }

    fn insert_memory_with_content(conn: &Connection, content: &str, updated_at: i64) -> i64 {
        conn.execute(
            "INSERT INTO memories
                (project_path, category, content, normalized_hash,
                 source_type, seen_count, retrieval_count,
                 first_seen_at, last_seen_at, verification_status,
                 status, created_at, updated_at)
             VALUES ('/tmp/search', 'CONSTRAINTS', ?1, ?2,
                     'historian', 1, 0,
                     1000, 1000, 'unverified',
                     'active', 1000, ?3)",
            (content, format!("{:x}", md5::compute(content)), updated_at),
        )
        .expect("insert memory");
        let id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO memories_fts(rowid, content, category) VALUES (?1, ?2, 'CONSTRAINTS')",
            (id, content),
        )
        .expect("index memory");
        id
    }

    #[test]
    fn like_search_matches_a_backslash_literally() {
        // Two-character queries take the LIKE path. `\n` must find the memory
        // containing a literal backslash-n, not every memory containing an `n`.
        let conn = make_memory_db();
        let literal = insert_memory_with_content(&conn, r"join lines with \n here", 1000);
        insert_memory_with_content(&conn, "nothing special", 2000);
        insert_memory_with_content(&conn, r"the tree lives under C:\Users\dev", 3000);

        let rows =
            get_memories(&conn, None, None, None, None, Some(r"\n"), 100, 0).expect("get_memories");
        assert_eq!(rows.iter().map(|m| m.id).collect::<Vec<_>>(), vec![literal]);

        // A Windows path whose FTS tokens match nothing exactly falls back to
        // LIKE, which must also treat the backslash literally.
        let rows = get_memories(&conn, None, None, None, None, Some(r"C:\Users\de"), 100, 0)
            .expect("get_memories");
        assert_eq!(rows.len(), 1, "windows path search: {rows:?}");
        assert!(rows[0].content.contains(r"C:\Users\dev"));
    }

    #[test]
    fn a_page_past_the_fts_results_does_not_switch_to_like_results() {
        let conn = make_memory_db();
        for i in 0..3 {
            insert_memory_with_content(&conn, &format!("alpha fact {i}"), 1000 + i);
        }
        // LIKE '%alpha%' also matches these; FTS's whole-token match does not.
        for i in 0..3 {
            insert_memory_with_content(&conn, &format!("alphabet soup {i}"), 2000 + i);
        }

        let page = |offset| {
            get_memories(&conn, None, None, None, None, Some("alpha"), 2, offset)
                .expect("get_memories")
                .into_iter()
                .map(|m| m.content)
                .collect::<Vec<_>>()
        };
        let mut seen = page(0);
        seen.extend(page(2));
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|c| c.starts_with("alpha fact")), "{seen:?}");
        assert_eq!(page(4), Vec::<String>::new());

        // With no FTS match at all, every page comes from LIKE consistently.
        let like_page = |offset| {
            get_memories(&conn, None, None, None, None, Some("phabe"), 2, offset)
                .expect("get_memories")
                .len()
        };
        assert_eq!((like_page(0), like_page(2), like_page(4)), (2, 1, 0));
    }

    /// Insert a memory with an explicit ID, indexed in FTS like the plugin does.
    fn insert_memory_row(
        conn: &Connection,
        id: i64,
        project_path: &str,
        category: &str,
        status: &str,
        content: &str,
    ) {
        conn.execute(
            "INSERT INTO memories
                (id, project_path, category, content, normalized_hash,
                 source_type, seen_count, retrieval_count,
                 first_seen_at, last_seen_at, verification_status,
                 status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5,
                     'historian', 1, 0,
                     1000, 1000, 'unverified',
                     ?6, 1000, ?7)",
            (
                id,
                project_path,
                category,
                content,
                format!("{:x}", md5::compute(content)),
                status,
                1000 + id,
            ),
        )
        .expect("insert memory");
        conn.execute(
            "INSERT INTO memories_fts(rowid, content, category) VALUES (?1, ?2, ?3)",
            (id, content, category),
        )
        .expect("index memory");
    }

    fn search_ids(
        conn: &Connection,
        project: Option<&str>,
        status: Option<&str>,
        category: Option<&str>,
        search: &str,
        limit: i64,
        offset: i64,
    ) -> Vec<i64> {
        get_memories(
            conn,
            project,
            None,
            status,
            category,
            Some(search),
            limit,
            offset,
        )
        .expect("get_memories")
        .into_iter()
        .map(|m| m.id)
        .collect()
    }

    #[test]
    fn parse_memory_id_query_accepts_only_a_bare_or_hashed_id() {
        assert_eq!(parse_memory_id_query(Some("1451")), Some(1451));
        assert_eq!(parse_memory_id_query(Some("#1451")), Some(1451));
        assert_eq!(parse_memory_id_query(Some("  #1451 \t")), Some(1451));
        for text in [
            "",
            "#",
            "# 1451",
            "1451a",
            "#14 51",
            "-5",
            "+5",
            "##5",
            "memory 5",
            "99999999999999999999",
        ] {
            assert_eq!(parse_memory_id_query(Some(text)), None, "{text:?}");
        }
        assert_eq!(parse_memory_id_query(None), None);
    }

    #[test]
    fn memory_id_search_returns_exact_memory_with_or_without_hash() {
        let conn = make_memory_db();
        insert_memory_row(
            &conn,
            1451,
            "/tmp/ids",
            "CONSTRAINTS",
            "active",
            "alpha fact",
        );
        insert_memory_row(
            &conn,
            1526,
            "/tmp/ids",
            "CONSTRAINTS",
            "active",
            "beta fact",
        );
        // A two-digit ID takes the LIKE text path rather than FTS.
        insert_memory_row(&conn, 42, "/tmp/ids", "CONSTRAINTS", "active", "gamma fact");

        for search in ["1451", "#1451", "  #1451  "] {
            assert_eq!(
                search_ids(&conn, None, None, None, search, 200, 0),
                vec![1451],
                "{search:?}"
            );
        }
        for search in ["42", "#42"] {
            assert_eq!(
                search_ids(&conn, None, None, None, search, 200, 0),
                vec![42],
                "{search:?}"
            );
        }
    }

    #[test]
    fn memory_id_search_puts_exact_match_first_without_duplicating_text_hits() {
        let conn = make_memory_db();
        // The memory's own text also contains its ID, so the text search
        // returns it too; it must appear exactly once, in first place. Its
        // text is long so FTS ranks it below the short hits: without the ID
        // lookup it would not come first.
        insert_memory_row(
            &conn,
            1451,
            "/tmp/ids",
            "WORKFLOW",
            "active",
            "decision kept after a long discussion about release timing, review load, \
             and several unrelated follow-ups, recorded as 1451",
        );
        insert_memory_row(
            &conn,
            1526,
            "/tmp/ids",
            "CONSTRAINTS",
            "active",
            "1451 1451",
        );
        insert_memory_row(
            &conn,
            1600,
            "/tmp/ids",
            "CONSTRAINTS",
            "active",
            "1451 again",
        );
        insert_memory_row(
            &conn,
            1700,
            "/tmp/ids",
            "CONSTRAINTS",
            "active",
            "unrelated",
        );

        for search in ["1451", "#1451"] {
            // Pin the premise: text ranking alone puts 1451 last.
            let text_only: Vec<i64> = query_memories(
                &conn,
                None,
                None,
                None,
                None,
                Some(search),
                None,
                false,
                200,
                0,
            )
            .expect("text search")
            .into_iter()
            .map(|m| m.id)
            .collect();
            assert_eq!(text_only.len(), 3, "{search:?}: {text_only:?}");
            assert_eq!(text_only.last(), Some(&1451), "{search:?}: {text_only:?}");

            let all = search_ids(&conn, None, None, None, search, 200, 0);
            assert_eq!(all[0], 1451, "{search:?}: {all:?}");
            let mut rest = all[1..].to_vec();
            rest.sort_unstable();
            assert_eq!(rest, vec![1526, 1600], "{search:?}: {all:?}");

            // Pages walk the same combined list: the exact match is on the
            // first page only, and no row is repeated or skipped.
            let mut paged = search_ids(&conn, None, None, None, search, 2, 0);
            assert_eq!(paged.len(), 2);
            paged.extend(search_ids(&conn, None, None, None, search, 2, 2));
            assert_eq!(paged, all, "{search:?}");
            assert!(search_ids(&conn, None, None, None, search, 2, 4).is_empty());
            assert_eq!(
                search_ids(&conn, None, None, None, search, 1, 0),
                vec![1451]
            );
        }
    }

    #[test]
    fn memory_id_search_stays_on_fts_when_the_exact_match_is_the_only_hit() {
        // FTS matches only memory 1451 itself. Showing it as the exact match
        // must not leave the text part empty and trigger the LIKE fallback,
        // which would add the substring-only hit on "14510".
        let conn = make_memory_db();
        insert_memory_row(
            &conn,
            1451,
            "/tmp/ids",
            "CONSTRAINTS",
            "active",
            "note 1451 here",
        );
        insert_memory_row(
            &conn,
            1460,
            "/tmp/ids",
            "CONSTRAINTS",
            "active",
            "ticket 14510",
        );

        assert_eq!(
            search_ids(&conn, None, None, None, "1451", 200, 0),
            vec![1451]
        );
        assert!(search_ids(&conn, None, None, None, "1451", 1, 1).is_empty());
    }

    #[test]
    fn memory_id_search_does_not_override_view_filters() {
        let conn = make_memory_db();
        insert_memory_row(
            &conn,
            1451,
            "/tmp/ids-a",
            "WORKFLOW",
            "archived",
            "old rule",
        );
        insert_memory_row(
            &conn,
            1526,
            "/tmp/ids-a",
            "CONSTRAINTS",
            "active",
            "see 1451",
        );
        insert_memory_row(&conn, 2000, "/tmp/ids-b", "CONSTRAINTS", "active", "other");
        insert_memory_row(
            &conn,
            2001,
            "/tmp/ids-a",
            "CONSTRAINTS",
            "active",
            "cites 2000",
        );

        // Status: 1451 is archived, so an active-only view shows text hits only.
        assert_eq!(
            search_ids(&conn, None, Some("active"), None, "#1451", 200, 0),
            vec![1526]
        );
        // Category: 1451 is WORKFLOW, so a CONSTRAINTS view shows text hits only.
        assert_eq!(
            search_ids(&conn, None, None, Some("CONSTRAINTS"), "1451", 200, 0),
            vec![1526]
        );
        // Project: 2000 lives in another project.
        let project_a = stable_dir_identity("/tmp/ids-a");
        assert_eq!(
            search_ids(&conn, Some(&project_a), None, None, "#2000", 200, 0),
            vec![2001]
        );
        // Matching filters still surface the exact match first.
        assert_eq!(
            search_ids(
                &conn,
                Some(&project_a),
                Some("archived"),
                None,
                "1451",
                200,
                0
            ),
            vec![1451]
        );
        let project_b = stable_dir_identity("/tmp/ids-b");
        assert_eq!(
            search_ids(
                &conn,
                Some(&project_b),
                None,
                Some("CONSTRAINTS"),
                "#2000",
                200,
                0
            ),
            vec![2000]
        );
    }

    #[test]
    fn memory_id_search_for_a_missing_id_returns_text_results_only() {
        let conn = make_memory_db();
        insert_memory_row(
            &conn,
            10,
            "/tmp/ids",
            "CONSTRAINTS",
            "active",
            "see 9999 later",
        );
        insert_memory_row(&conn, 11, "/tmp/ids", "CONSTRAINTS", "active", "unrelated");

        assert_eq!(
            search_ids(&conn, None, None, None, "9999", 200, 0),
            vec![10]
        );
        assert_eq!(
            search_ids(&conn, None, None, None, "#9999", 200, 0),
            vec![10]
        );
        assert!(search_ids(&conn, None, None, None, "#8888", 200, 0).is_empty());
    }

    #[test]
    fn ordinary_text_search_is_unaffected_by_id_lookup() {
        let conn = make_memory_db();
        insert_memory_row(&conn, 1, "/tmp/ids", "CONSTRAINTS", "active", "alpha fact");
        insert_memory_row(
            &conn,
            2,
            "/tmp/ids",
            "CONSTRAINTS",
            "active",
            "memory 1 alpha",
        );
        insert_memory_row(&conn, 3, "/tmp/ids", "CONSTRAINTS", "active", "beta");

        let mut alpha = search_ids(&conn, None, None, None, "alpha", 200, 0);
        alpha.sort_unstable();
        assert_eq!(alpha, vec![1, 2]);
        // Text that merely contains a number is not an ID lookup: memory 1 is
        // not pulled in ahead of the text match.
        assert_eq!(
            search_ids(&conn, None, None, None, "memory 1", 200, 0),
            vec![2]
        );
    }

    #[test]
    fn enumerate_memory_projects_empty_db_returns_empty() {
        let conn = make_memory_db();
        let rows = enumerate_memory_projects(&conn).expect("enumerate");
        assert!(
            rows.is_empty(),
            "empty db should produce empty picker, got {rows:?}"
        );
    }
}

#[cfg(test)]
mod pre_vn_degrade_tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn missing_task_schedule_state_returns_empty() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(get_task_schedule_state(&conn).unwrap().is_empty());
        assert!(get_dreamer_projects(&conn).unwrap().is_empty());
    }

    #[test]
    fn dream_runs_without_parent_session_id_still_load() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE dream_runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                project_path TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                finished_at INTEGER NOT NULL,
                holder_id TEXT,
                tasks_json TEXT,
                tasks_succeeded INTEGER,
                tasks_failed INTEGER,
                smart_notes_surfaced INTEGER,
                smart_notes_pending INTEGER,
                memory_changes_json TEXT
            );
            INSERT INTO dream_runs
                (project_path, started_at, finished_at, holder_id, tasks_json,
                 tasks_succeeded, tasks_failed, smart_notes_surfaced, smart_notes_pending,
                 memory_changes_json)
            VALUES ('dir:proj', 10, 20, 'holder', '[]', 1, 0, 0, 0, NULL);",
        )
        .unwrap();

        let runs = get_dream_runs(&conn, None, 10).expect("pre-parent dream runs should load");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].project_path, "dir:proj");
        assert_eq!(runs[0].parent_session_id, None);
    }

    #[test]
    fn old_notes_without_late_columns_return_default_nulls() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE notes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                type TEXT NOT NULL DEFAULT 'session',
                status TEXT NOT NULL DEFAULT 'active',
                content TEXT NOT NULL,
                session_id TEXT,
                project_path TEXT,
                surface_condition TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            INSERT INTO notes (type, status, content, session_id, project_path, surface_condition, created_at, updated_at)
            VALUES ('session', 'active', 'session note', 'ses_1', NULL, NULL, 10, 11);
            INSERT INTO notes (type, status, content, session_id, project_path, surface_condition, created_at, updated_at)
            VALUES ('smart', 'ready', 'smart note', NULL, 'dir:proj', 'always', 12, 13);",
        )
        .unwrap();

        let session_notes = get_session_notes(&conn, "ses_1").expect("session notes");
        assert_eq!(session_notes.len(), 1);
        assert_eq!(session_notes[0].content, "session note");
        assert_eq!(session_notes[0].last_checked_at, None);
        assert_eq!(session_notes[0].ready_at, None);
        assert_eq!(session_notes[0].ready_reason, None);

        let smart_notes = get_smart_notes(&conn, "dir:proj").expect("smart notes");
        assert_eq!(smart_notes.len(), 1);
        assert_eq!(smart_notes[0].content, "smart note");
        assert_eq!(smart_notes[0].last_checked_at, None);
        assert_eq!(smart_notes[0].ready_at, None);
        assert_eq!(smart_notes[0].ready_reason, None);
    }

    #[test]
    fn missing_notes_table_returns_empty() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(get_session_notes(&conn, "ses_1").unwrap().is_empty());
        assert!(get_smart_notes(&conn, "dir:proj").unwrap().is_empty());
    }
}

#[cfg(test)]
mod dream_run_memory_changes_tests {
    //! #221: Dreamer v2 persists the exact changed ids in
    //! `memory_changes_json` ({writtenIds, archivedIds, mergedIds}). The
    //! drill-down should read those directly (exact) and fall back to the
    //! time-window reconstruction only for older counts-only rows.
    use super::*;
    use rusqlite::Connection;

    fn make_db() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                project_path TEXT NOT NULL,
                category TEXT NOT NULL,
                content TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active',
                created_at INTEGER,
                updated_at INTEGER,
                superseded_by_memory_id INTEGER
            );
            CREATE TABLE dream_runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                project_path TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                finished_at INTEGER NOT NULL,
                holder_id TEXT,
                tasks_json TEXT,
                tasks_succeeded INTEGER,
                tasks_failed INTEGER,
                smart_notes_surfaced INTEGER,
                smart_notes_pending INTEGER,
                memory_changes_json TEXT,
                parent_session_id TEXT
            );",
        )
        .expect("schema");
        conn
    }

    fn insert_memory(conn: &Connection, id: i64, status: &str, created: i64, updated: i64) {
        conn.execute(
            "INSERT INTO memories (id, project_path, category, content, status, created_at, updated_at)
             VALUES (?1, 'dir:proj', 'PROJECT_RULES', ?2, ?3, ?4, ?5)",
            (id, format!("memory {id}"), status, created, updated),
        )
        .expect("insert memory");
    }

    fn insert_run(conn: &Connection, changes_json: Option<&str>) -> i64 {
        conn.execute(
            "INSERT INTO dream_runs (project_path, started_at, finished_at, holder_id, tasks_json, tasks_succeeded, tasks_failed, smart_notes_surfaced, smart_notes_pending, memory_changes_json)
             VALUES ('dir:proj', 1000, 2000, 'h', '[]', 1, 0, 0, 0, ?1)",
            [changes_json],
        )
        .expect("insert run");
        conn.last_insert_rowid()
    }

    #[test]
    fn uses_exact_ids_when_present() {
        let conn = make_db();
        // A memory created LONG before the run window — the time-window path
        // would MISS it, so finding it proves the exact-id path was taken.
        insert_memory(&conn, 10, "active", 1, 1);
        insert_memory(&conn, 11, "archived", 1, 1);
        let run = insert_run(
            &conn,
            Some(
                r#"{"written":1,"archived":1,"merged":0,"writtenIds":[10],"archivedIds":[11],"mergedIds":[]}"#,
            ),
        );

        let detail = get_dream_run_memory_changes(&conn, run).expect("detail");
        assert_eq!(detail.written.len(), 1);
        assert_eq!(detail.written[0].id, 10);
        assert_eq!(detail.archived.len(), 1);
        assert_eq!(detail.archived[0].id, 11);
        assert!(detail.merged.is_empty());
    }

    #[test]
    fn skips_ids_no_longer_present() {
        let conn = make_db();
        insert_memory(&conn, 10, "active", 1, 1);
        // id 99 referenced by the run but since deleted → silently dropped.
        let run = insert_run(
            &conn,
            Some(
                r#"{"written":2,"archived":0,"merged":0,"writtenIds":[10,99],"archivedIds":[],"mergedIds":[]}"#,
            ),
        );
        let detail = get_dream_run_memory_changes(&conn, run).expect("detail");
        assert_eq!(detail.written.len(), 1);
        assert_eq!(detail.written[0].id, 10);
    }

    #[test]
    fn falls_back_to_time_window_for_counts_only_rows() {
        let conn = make_db();
        // Created INSIDE the window → time-window path classifies it as written.
        insert_memory(&conn, 20, "active", 1500, 1500);
        // counts-only blob (legacy run): no *Ids arrays.
        let run = insert_run(&conn, Some(r#"{"written":1,"archived":0,"merged":0}"#));
        let detail = get_dream_run_memory_changes(&conn, run).expect("detail");
        assert_eq!(detail.written.len(), 1);
        assert_eq!(detail.written[0].id, 20);
    }

    #[test]
    fn empty_id_arrays_short_circuit_to_empty() {
        let conn = make_db();
        // A memory created in-window that the time-window path WOULD pick up —
        // but the run explicitly recorded empty id arrays, so the exact path
        // must win and return nothing.
        insert_memory(&conn, 30, "active", 1500, 1500);
        let run = insert_run(
            &conn,
            Some(
                r#"{"written":0,"archived":0,"merged":0,"writtenIds":[],"archivedIds":[],"mergedIds":[]}"#,
            ),
        );
        let detail = get_dream_run_memory_changes(&conn, run).expect("detail");
        assert!(detail.written.is_empty());
        assert!(detail.archived.is_empty());
        assert!(detail.merged.is_empty());
    }
}

#[cfg(test)]
mod external_cache_incremental_tests {
    use super::*;
    use crate::external_cache_sessions;
    use std::fs::{self, File};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn set_modified_time(path: &Path, modified: SystemTime) {
        File::open(path)
            .expect("open fixture")
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .expect("set fixture mtime");
    }

    #[test]
    fn incremental_external_load_skips_unchanged_files_and_reads_touched_files() {
        external_cache_sessions::clear_caches_for_tests();
        let dir = tempfile::tempdir().expect("fixture directory");
        let path = dir.path().join("project/session.jsonl");
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("create fixture parent");
        fs::write(
            &path,
            r#"{"type":"assistant","uuid":"cc-main-1","sessionId":"cc-session","timestamp":"2030-01-01T00:00:05.000Z","cwd":"/tmp/proj","isSidechain":false,"message":{"usage":{"input_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":25,"output_tokens":5}}}
"#,
        )
        .expect("write fixture");

        let since_timestamp = 1_893_456_000_000;
        set_modified_time(&path, UNIX_EPOCH + Duration::from_secs(1));
        external_cache_sessions::set_claude_code_test_root_for_tests(dir.path().to_path_buf());
        assert!(load_raw_claude_code_cache_events(200, Some(since_timestamp)).is_empty());

        set_modified_time(
            &path,
            UNIX_EPOCH + Duration::from_millis((since_timestamp + 10_000) as u64),
        );
        external_cache_sessions::clear_caches_for_tests();
        external_cache_sessions::set_claude_code_test_root_for_tests(dir.path().to_path_buf());
        let rows = load_raw_claude_code_cache_events(200, Some(since_timestamp));

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message_id, "cc-main-1");
        external_cache_sessions::clear_caches_for_tests();
    }
}

#[cfg(test)]
mod broca_cache_tests {
    use super::*;

    /// Broca's production schema: one row per billing segment, the session
    /// and usage living inside `segment_json`.
    fn store() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE export_facts (export_seq INTEGER PRIMARY KEY, fact_id TEXT UNIQUE,
                                        run_id TEXT NOT NULL, segment_json TEXT NOT NULL);",
        )
        .unwrap();
        conn
    }

    fn insert(
        conn: &Connection,
        fact: &str,
        run: &str,
        identity: &serde_json::Value,
        ts: i64,
        usage: serde_json::Value,
    ) {
        let segment = serde_json::json!({
            "run_id": run, "session": identity, "provider": "anthropic", "model": "claude",
            "occurred_at_ms": ts, "usage": usage,
        });
        conn.execute(
            "INSERT INTO export_facts (fact_id, run_id, segment_json) VALUES (?1, ?2, ?3)",
            params![fact, run, segment.to_string()],
        )
        .unwrap();
    }

    fn identity(session: &str) -> serde_json::Value {
        serde_json::json!({"project_root": "/work", "harness": "broca", "session": session})
    }

    /// Two runs in one Alfonso session, shaped like the live
    /// `alfonso:bg_dispatch_*` case: a long multi-step first run whose summed
    /// prompt dwarfs the short second run. The first run is split over two
    /// facts (a refrozen config), and the second run omits
    /// `cache_write_tokens` the way Broca does for OpenAI-family providers.
    fn two_run_session() -> (Connection, String) {
        let conn = store();
        let id = identity("alfonso:bg_dispatch_test");
        insert(
            &conn,
            "f1",
            "r1",
            &id,
            1_000,
            serde_json::json!({"input_tokens": 40_000, "cached_input_tokens": 600_000,
                               "cache_write_tokens": 5_000, "output_tokens": 3}),
        );
        insert(
            &conn,
            "f2",
            "r1",
            &id,
            1_000,
            serde_json::json!({"input_tokens": 20_944, "cached_input_tokens": 408_128,
                               "cache_write_tokens": 7_000, "output_tokens": 3}),
        );
        insert(
            &conn,
            "f3",
            "r2",
            &id,
            2_000,
            serde_json::json!({"input_tokens": 993, "cached_input_tokens": 114_560,
                               "output_tokens": 457}),
        );
        (conn, id.to_string())
    }

    #[test]
    fn multi_step_runs_are_aggregates_never_classified_against_the_previous_run() {
        let (conn, session) = two_run_session();
        let rows = load_broca_cache_events_from_conn(&conn, &session, None, None, None).unwrap();
        assert_eq!(rows.len(), 2);
        // The refrozen run's two facts are summed back into one run.
        assert_eq!(
            (
                rows[0].input_tokens,
                rows[0].cache_read,
                rows[0].cache_write
            ),
            (60_944, 1_008_128, 12_000)
        );
        let events = build_db_cache_events(rows, false);
        for event in &events {
            assert!(event.aggregate);
            assert_eq!(event.severity, "aggregate");
            assert_eq!(event.cause, None);
            assert!(!event.is_drop);
        }
        // The second run reads 114,560 of its own 115,553-token total: its
        // own cached share, not 10.6% of the previous run's summed prompt.
        let share = events[1].hit_ratio;
        assert!((share - 114_560.0 / 115_553.0).abs() < 1e-9, "{share}");
    }

    #[test]
    fn first_run_of_a_session_is_a_cold_start_and_later_runs_are_not() {
        let (conn, session) = two_run_session();
        let events = build_db_cache_events(
            load_broca_cache_events_from_conn(&conn, &session, None, None, None).unwrap(),
            false,
        );
        assert!(events[0].cold_start);
        assert!(!events[1].cold_start);
        // A window that starts after the first run must not relabel the
        // oldest loaded run as the session's cold start.
        let tail = build_db_cache_events(
            load_broca_cache_events_from_conn(&conn, &session, None, Some(1), None).unwrap(),
            false,
        );
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].message_id, "r2");
        assert!(!tail[0].cold_start);
        let since =
            load_broca_cache_events_from_conn(&conn, &session, None, None, Some(2_000)).unwrap();
        assert_eq!(since.len(), 1);
        assert!(!build_db_cache_events(since, false)[0].cold_start);
    }

    #[test]
    fn lone_cold_first_run_is_a_cold_start_not_a_miss() {
        let conn = store();
        let id = identity("alfonso:oneshot-test");
        insert(
            &conn,
            "f1",
            "r1",
            &id,
            1_000,
            serde_json::json!({"input_tokens": 20_664, "cached_input_tokens": 0,
                               "output_tokens": 667}),
        );
        let events = build_db_cache_events(
            load_broca_cache_events_from_conn(&conn, &id.to_string(), None, None, None).unwrap(),
            false,
        );
        assert_eq!(events.len(), 1);
        assert!(events[0].cold_start);
        assert!(events[0].cache_reported);
        assert_eq!(events[0].severity, "aggregate");
        assert_ne!(events[0].severity, "full_bust");
    }

    #[test]
    fn missing_cache_write_field_is_reported_as_absent_not_zero() {
        let (conn, session) = two_run_session();
        let events = build_db_cache_events(
            load_broca_cache_events_from_conn(&conn, &session, None, None, None).unwrap(),
            false,
        );
        assert!(events[0].cache_write_reported);
        assert_eq!(events[0].cache_write, 12_000);
        assert!(!events[1].cache_write_reported);
        assert_eq!(events[1].cache_write, 0);
    }

    #[test]
    fn errored_run_fact_is_listed_with_its_terminal_reason() {
        // Shaped like the live alfonso:bg_0000000000000004 fact: one
        // segment, terminal_reason "error", full usage recorded.
        let conn = store();
        let id = identity("alfonso:bg_errored");
        let segment = serde_json::json!({
            "run_id": "r1", "session": id, "provider": "anthropic", "model": "claude",
            "occurred_at_ms": 1_000, "terminal_reason": "error",
            "usage": {"input_tokens": 208, "cached_input_tokens": 17_508_236,
                      "cache_write_tokens": 446_973, "output_tokens": 43_166},
        });
        conn.execute(
            "INSERT INTO export_facts (fact_id, run_id, segment_json) VALUES ('f1', 'r1', ?1)",
            params![segment.to_string()],
        )
        .unwrap();
        let sessions = load_broca_cache_sessions_from_conn(&conn, None, 10).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title.as_deref(), Some("alfonso:bg_errored"));
        let events = build_db_cache_events(
            load_broca_cache_events_from_conn(&conn, &sessions[0].session_id, None, None, None)
                .unwrap(),
            false,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].finish.as_deref(), Some("error"));
        assert_eq!(events[0].severity, "aggregate");
        assert!(events[0].cold_start);
    }

    #[test]
    fn cache_reads_and_writes_are_reported_independently() {
        // Reads absent, writes present: the reads must read as unreported
        // even though the write key exists, and the reverse for writes.
        let conn = store();
        let id = identity("alfonso:keys");
        insert(
            &conn,
            "f1",
            "r1",
            &id,
            1_000,
            serde_json::json!({"input_tokens": 10, "cache_write_tokens": 7}),
        );
        insert(
            &conn,
            "f2",
            "r2",
            &id,
            2_000,
            serde_json::json!({"input_tokens": 10, "cached_input_tokens": 90}),
        );
        let events = build_db_cache_events(
            load_broca_cache_events_from_conn(&conn, &id.to_string(), None, None, None).unwrap(),
            false,
        );
        assert!(!events[0].cache_reported);
        assert!(events[0].cache_write_reported);
        assert_eq!(events[0].cache_write, 7);
        assert!(events[1].cache_reported);
        assert!(!events[1].cache_write_reported);
        assert_eq!(events[1].cache_read, 90);
    }

    #[test]
    fn missing_cache_read_and_write_fields_leave_the_run_unreported() {
        let conn = store();
        let id = identity("alfonso:consult-test");
        insert(&conn, "f1", "r1", &id, 1_000, serde_json::json!({}));
        let events = build_db_cache_events(
            load_broca_cache_events_from_conn(&conn, &id.to_string(), None, None, None).unwrap(),
            false,
        );
        assert!(!events[0].cache_reported);
        assert!(!events[0].cache_write_reported);
        assert_eq!(events[0].severity, "aggregate");
    }

    #[test]
    fn non_broca_cache_counts_are_reported_per_request() {
        let event = RawDbCacheEvent {
            harness: Harness::Opencode,
            message_id: "m1".to_string(),
            session_id: "s1".to_string(),
            timestamp: 100,
            input_tokens: 10,
            cache_read: 0,
            cache_write: 0,
            cache_reported: true,
            total_tokens: 10,
            agent: None,
            finish: None,
            native_turn_id: None,
            context_limit: None,
            provider: None,
            model: None,
            broca: None,
        };
        let events = build_db_cache_events(vec![event], false);
        assert!(events[0].cache_reported);
        assert!(events[0].cache_write_reported);
        assert!(!events[0].aggregate);
        let json = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(json["cache_reported"], true);
        assert_eq!(json["aggregate"], false);
    }

    #[test]
    fn broca_store_is_opened_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run-index.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE export_facts (run_id TEXT);")
            .unwrap();
        let conn = open_broca_store(&path).unwrap();
        assert!(conn
            .execute("INSERT INTO export_facts VALUES ('run')", [])
            .is_err());
        assert!(open_broca_store(&dir.path().join("missing.db")).is_err());
    }

    fn step_usage(input: i64, read: Option<i64>, write: Option<i64>) -> broca_wal::StepUsage {
        broca_wal::StepUsage {
            input_tokens: Some(input),
            cached_input_tokens: read,
            cache_write_tokens: write,
            output_tokens: Some(10),
        }
    }

    fn wal_step(
        step_id: u64,
        ts_ms: Option<i64>,
        model: &str,
        usage: broca_wal::StepUsage,
    ) -> broca_wal::WalStep {
        broca_wal::WalStep {
            step_id,
            ts_ms,
            usage,
            finish_reason: Some("tool_calls".to_string()),
            provider: Some("anthropic".to_string()),
            model: Some(model.to_string()),
            request_body_len: None,
        }
    }

    fn wal_run(run_id: &str, ts_ms: i64, steps: Vec<broca_wal::WalStep>) -> broca_wal::WalRun {
        broca_wal::WalRun {
            run_id: run_id.to_string(),
            ts_ms: Some(ts_ms),
            provider: Some("anthropic".to_string()),
            model: Some("claude-opus-5".to_string()),
            context_limit: None,
            steps,
            finished: true,
        }
    }

    fn wal_events(
        conn: &Connection,
        identity: &serde_json::Value,
        runs: &[broca_wal::WalRun],
    ) -> Vec<DbCacheEvent> {
        build_db_cache_events(
            load_broca_cache_events_from_conn(conn, &identity.to_string(), Some(runs), None, None)
                .unwrap(),
            false,
        )
    }

    fn ids(events: &[DbCacheEvent]) -> Vec<&str> {
        events.iter().map(|e| e.message_id.as_str()).collect()
    }

    /// One four-step Anthropic run, finished (so it also has a total): a
    /// cold write, a warm-up, a steady step, then a step that lost most of
    /// the cached prefix.
    fn stepped_session() -> (Connection, serde_json::Value, Vec<broca_wal::WalRun>) {
        let conn = store();
        let id = identity("alfonso:bg_steps");
        insert(
            &conn,
            "f1",
            "r1",
            &id,
            1_100,
            serde_json::json!({"input_tokens": 5_030, "cached_input_tokens": 9_300,
                               "cache_write_tokens": 4_600, "output_tokens": 40}),
        );
        // (step_id, ts_ms, input, cached reads, cache writes)
        let steps = [
            (1, 1_010, 5_000, 0, 4_000),
            (2, 1_020, 10, 4_000, 300),
            (3, 1_030, 10, 4_300, 200),
            (4, 1_040, 10, 1_000, 100),
        ]
        .into_iter()
        .map(|(step, ts, input, read, write)| {
            wal_step(
                step,
                Some(ts),
                "claude-opus-5",
                step_usage(input, Some(read), Some(write)),
            )
        })
        .collect();
        (conn, id, vec![wal_run("r1", 1_000, steps)])
    }

    #[test]
    fn compatibility_stop_does_not_add_later_index_totals() {
        let (conn, id, runs) = stepped_session();
        insert(
            &conn,
            "later",
            "r2",
            &id,
            2000,
            serde_json::json!({"input_tokens": 999}),
        );
        let rows = load_broca_cache_events_with_compatibility(
            &conn,
            &id.to_string(),
            None,
            Some(&runs),
            false,
            None,
            None,
        )
        .unwrap();
        let events = build_db_cache_events(rows, false);
        assert_eq!(ids(&events), ["r1#1", "r1#2", "r1#3", "r1#4"]);
        assert!(events.iter().all(|e| !e.aggregate));
    }

    #[test]
    fn wal_steps_replace_the_run_total_and_are_classified_step_against_step() {
        let (conn, id, runs) = stepped_session();
        let events = wal_events(&conn, &id, &runs);
        assert_eq!(ids(&events), ["r1#1", "r1#2", "r1#3", "r1#4"]);
        assert!(events.iter().all(|e| !e.aggregate && e.turn_id == "r1"));
        let severities: Vec<_> = events.iter().map(|e| e.severity.as_str()).collect();
        assert_eq!(severities, ["info", "stable", "stable", "bust"]);
        assert!(events[0].cold_start);
        assert!(events[1..].iter().all(|e| !e.cold_start));
        // Step 4 read 1,000 of the 4,500 tokens step 3 left cached.
        assert!((events[3].hit_ratio - 1_000.0 / 4_500.0).abs() < 1e-9);
        assert_eq!(events[3].cache_read, 1_000);
        assert_eq!(events[3].model.as_deref(), Some("claude-opus-5"));
        assert_eq!(events[3].provider.as_deref(), Some("anthropic"));
        assert_eq!(events[3].finish.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn without_a_readable_wal_a_session_falls_back_to_run_totals() {
        let (conn, id, _) = stepped_session();
        let events = build_db_cache_events(
            load_broca_cache_events_from_conn(&conn, &id.to_string(), None, None, None).unwrap(),
            false,
        );
        assert_eq!(ids(&events), ["r1"]);
        assert!(events[0].aggregate && events[0].cold_start);
        assert_eq!(events[0].severity, "aggregate");
        assert_eq!(events[0].cache_read, 9_300);
    }

    #[test]
    fn steps_of_a_run_in_progress_show_before_it_has_a_total() {
        let (conn, id, mut runs) = stepped_session();
        // r2 is still going: the WAL has two finished steps, the run index
        // has no fact for it yet.
        let mut live = wal_run(
            "r2",
            2_000,
            vec![
                wal_step(
                    1,
                    Some(2_010),
                    "claude-opus-5",
                    step_usage(10, Some(4_500), Some(50)),
                ),
                wal_step(
                    2,
                    Some(2_020),
                    "claude-opus-5",
                    step_usage(10, Some(4_550), Some(50)),
                ),
            ],
        );
        live.finished = false;
        runs.push(live);
        let events = wal_events(&conn, &id, &runs);
        assert_eq!(
            ids(&events),
            ["r1#1", "r1#2", "r1#3", "r1#4", "r2#1", "r2#2"]
        );
        assert!(events[4..].iter().all(|e| !e.aggregate && !e.cold_start));
        assert_eq!(events[5].severity, "stable");

        // Live mode asks for what changed since its last row: the whole
        // in-progress run, never the finished one before it.
        let since = load_broca_cache_events_from_conn(
            &conn,
            &id.to_string(),
            Some(&runs),
            None,
            Some(2_015),
        )
        .unwrap();
        let since_ids: Vec<_> = since.iter().map(|r| r.message_id.as_str()).collect();
        assert_eq!(since_ids, ["r2#1", "r2#2"]);
    }

    #[test]
    fn a_wal_run_with_no_finished_step_keeps_its_total() {
        let (conn, id, _) = stepped_session();
        let events = wal_events(&conn, &id, &[wal_run("r1", 1_000, Vec::new())]);
        assert_eq!(ids(&events), ["r1"]);
        assert!(events[0].aggregate);
    }

    #[test]
    fn runs_missing_from_the_wal_stay_totals_beside_stepped_runs() {
        let conn = store();
        let id = identity("alfonso:mixed");
        // A run the WAL no longer shows steps for: a total only.
        insert(
            &conn,
            "f1",
            "r1",
            &id,
            1_000,
            serde_json::json!({"input_tokens": 100, "cached_input_tokens": 50_000,
                               "cache_write_tokens": 900, "output_tokens": 10}),
        );
        insert(
            &conn,
            "f2",
            "r2",
            &id,
            2_100,
            serde_json::json!({"input_tokens": 20, "cached_input_tokens": 5_100,
                               "cache_write_tokens": 200, "output_tokens": 20}),
        );
        let runs = [wal_run(
            "r2",
            2_000,
            vec![
                wal_step(1, Some(2_010), "m", step_usage(10, Some(5_000), Some(100))),
                wal_step(2, Some(2_020), "m", step_usage(10, Some(100), Some(100))),
            ],
        )];
        let events = wal_events(&conn, &id, &runs);
        assert_eq!(ids(&events), ["r1", "r2#1", "r2#2"]);
        assert!(events[0].aggregate && events[0].cold_start);
        assert_eq!(events[0].severity, "aggregate");
        // The first step after a run total has no comparable predecessor, so
        // it is not measured against the whole previous run.
        assert!(!events[1].aggregate && !events[1].cold_start);
        assert_eq!(events[1].severity, "stable");
        // The second step is measured against the first.
        assert_eq!(events[2].severity, "bust");
        assert_eq!(events[1].turn_id, events[2].turn_id);
        assert_ne!(events[0].turn_id, events[1].turn_id);
    }

    #[test]
    fn a_run_total_between_stepped_runs_breaks_the_step_comparison() {
        let (conn, id, mut runs) = stepped_session();
        let usage = serde_json::json!({"input_tokens": 10, "cached_input_tokens": 100,
                                       "cache_write_tokens": 10, "output_tokens": 10});
        // r2 has a total but no WAL steps; r3 has WAL steps.
        insert(&conn, "f2", "r2", &id, 2_000, usage.clone());
        insert(&conn, "f3", "r3", &id, 3_100, usage);
        runs.push(wal_run(
            "r3",
            3_000,
            vec![wal_step(
                1,
                Some(3_010),
                "m",
                step_usage(10, Some(100), Some(10)),
            )],
        ));
        let events = wal_events(&conn, &id, &runs);
        let last = events.last().unwrap();
        assert_eq!(last.message_id, "r3#1");
        assert!(events[events.len() - 2].aggregate);
        // Reading 100 tokens would be a bust against r1's last step, but a run
        // total sits between them, so there is no step to compare with.
        assert_eq!(last.severity, "stable");
    }

    #[test]
    fn each_step_and_run_carries_the_model_that_served_it() {
        let conn = store();
        let id = identity("alfonso:models");
        // A run total whose configuration was refrozen onto a second model:
        // the run reports the model it ended on.
        let usage = serde_json::json!({"input_tokens": 10, "cached_input_tokens": 10});
        for (fact, model) in [("f1", "claude-sonnet-5"), ("f2", "claude-opus-5")] {
            let segment = serde_json::json!({
                "run_id": "r1", "session": id, "provider": "anthropic", "model": model,
                "occurred_at_ms": 1_000, "usage": usage,
            });
            conn.execute(
                "INSERT INTO export_facts (fact_id, run_id, segment_json) VALUES (?1, 'r1', ?2)",
                params![fact, segment.to_string()],
            )
            .unwrap();
        }
        let steps = vec![
            wal_step(
                1,
                Some(2_010),
                "claude-sonnet-5",
                step_usage(10, Some(10), None),
            ),
            wal_step(
                2,
                Some(2_020),
                "claude-opus-5-5",
                step_usage(10, Some(10), None),
            ),
        ];
        let events = wal_events(&conn, &id, &[wal_run("r2", 2_000, steps)]);
        let models: Vec<_> = events.iter().map(|e| e.model.as_deref()).collect();
        assert_eq!(
            models,
            [
                Some("claude-opus-5"),
                Some("claude-sonnet-5"),
                Some("claude-opus-5-5")
            ]
        );
        assert_eq!(
            events[2].agent.as_deref(),
            Some("anthropic/claude-opus-5-5")
        );
    }

    #[test]
    fn a_step_without_reported_reads_is_unknown_and_not_a_baseline() {
        let conn = store();
        let id = identity("alfonso:reads");
        let steps = vec![
            wal_step(1, Some(1_010), "gpt-6", step_usage(10, Some(4_000), None)),
            // Reads and writes both omitted: not reported, not zero.
            wal_step(2, Some(1_020), "gpt-6", step_usage(10, None, None)),
            wal_step(3, Some(1_030), "gpt-6", step_usage(10, Some(4_000), None)),
        ];
        let events = wal_events(&conn, &id, &[wal_run("r1", 1_000, steps)]);
        assert!(!events[0].cache_write_reported);
        assert!(!events[1].cache_reported);
        assert!(!events[1].cache_write_reported);
        assert_eq!(events[1].cache_read, 0);
        assert_eq!(events[1].severity, "unknown");
        // Step 3 is measured against step 1, the last step that reported
        // reads: 4,000 of an expected 4,000 + 10 uncached input tokens.
        assert_eq!(events[2].severity, "stable");
        assert!((events[2].hit_ratio - 4_000.0 / 4_010.0).abs() < 1e-9);
    }

    #[test]
    fn steps_without_a_time_keep_their_step_order() {
        let conn = store();
        let id = identity("alfonso:no-ts");
        let usage = step_usage(10, None, None);
        let steps = vec![
            wal_step(1, None, "m", usage),
            wal_step(2, Some(1_050), "m", usage),
            wal_step(3, None, "m", usage),
            wal_step(4, Some(1_050), "m", usage),
        ];
        let events = wal_events(&conn, &id, &[wal_run("r1", 1_000, steps)]);
        assert_eq!(ids(&events), ["r1#1", "r1#2", "r1#3", "r1#4"]);
        let times: Vec<_> = events.iter().map(|e| e.timestamp).collect();
        assert_eq!(times, [1_050, 1_051, 1_052, 1_053]);
    }

    #[test]
    fn a_limit_keeps_the_newest_runs_whole() {
        let conn = store();
        let id = identity("alfonso:limit");
        let usage = step_usage(10, Some(10), None);
        let runs: Vec<_> = (1..=3)
            .map(|n| {
                let base = n * 1_000;
                wal_run(
                    &format!("r{n}"),
                    base,
                    vec![
                        wal_step(1, Some(base + 10), "m", usage),
                        wal_step(2, Some(base + 20), "m", usage),
                    ],
                )
            })
            .collect();
        let rows =
            load_broca_cache_events_from_conn(&conn, &id.to_string(), Some(&runs), Some(2), None)
                .unwrap();
        let events = build_db_cache_events(rows, false);
        assert_eq!(ids(&events), ["r2#1", "r2#2", "r3#1", "r3#2"]);
        assert!(events.iter().all(|e| !e.cold_start));
    }

    #[test]
    fn a_session_whose_only_run_is_in_progress_is_listed() {
        let conn = store();
        conn.execute_batch(
            "CREATE TABLE run_index (run_id TEXT PRIMARY KEY, session TEXT NOT NULL,
                                     state TEXT NOT NULL, state_changed_ms INTEGER);",
        )
        .unwrap();
        let finished = identity("alfonso:finished");
        let running = identity("alfonso:running");
        let usage = serde_json::json!({"input_tokens": 1});
        insert(&conn, "f1", "r1", &finished, 1_000, usage);
        for (run, session, state, ts) in [
            ("r1", &finished, "completed", 1_000),
            // A second run of an already-listed session, now active.
            ("r2", &finished, "active", 3_000),
            ("r3", &running, "active", 2_000),
            ("r4", &identity("alfonso:gone"), "cancelled", 4_000),
        ] {
            conn.execute(
                "INSERT INTO run_index (run_id, session, state, state_changed_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![run, session.to_string(), state, ts],
            )
            .unwrap();
        }
        let sessions = load_broca_cache_sessions_from_conn(&conn, None, 10).unwrap();
        let listed: Vec<_> = sessions
            .iter()
            .map(|s| (s.title.as_deref().unwrap(), s.last_activity_ms))
            .collect();
        assert_eq!(
            listed,
            [("alfonso:finished", 3_000), ("alfonso:running", 2_000)]
        );
        // The run index's identity is the same session id the facts give.
        assert_eq!(sessions[0].session_id, finished.to_string());
    }

    /// The grouping query the session list ran on every poll before
    /// `BrocaRunIndex`, kept as the reference the index must agree with.
    fn reference_list(conn: &Connection, limit: usize) -> Vec<(String, i64, bool)> {
        let mut stmt = conn
            .prepare(
                "SELECT identity, activity, running FROM (
                     SELECT identity, MAX(activity) AS activity, MAX(running) AS running,
                            ROW_NUMBER() OVER (ORDER BY MAX(activity) DESC, identity) AS rank
                     FROM (
                         SELECT json_extract(segment_json, '$.session') AS identity,
                                CAST(json_extract(segment_json, '$.occurred_at_ms') AS INTEGER) AS activity,
                                0 AS running
                         FROM export_facts
                         UNION ALL
                         SELECT CASE WHEN json_valid(session) THEN json(session) END, state_changed_ms, 1
                         FROM run_index WHERE state = 'active'
                     )
                     WHERE identity IS NOT NULL
                     GROUP BY identity HAVING MAX(activity) IS NOT NULL
                 )
                 WHERE rank <= ?1 OR running = 1
                 ORDER BY activity DESC, identity",
            )
            .unwrap();
        stmt.query_map(params![limit as i64], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? != 0))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn index_list(
        index: &mut broca_run_index::BrocaRunIndex,
        limit: usize,
    ) -> Vec<(String, i64, bool)> {
        index
            .list(limit)
            .into_iter()
            .map(|s| (s.identity, s.activity, s.running))
            .collect()
    }

    fn run(conn: &Connection, run: &str, session: &serde_json::Value, state: &str, ts: i64) {
        // Broca's own upsert: a terminal row never reopens, an open one is
        // updated in place (same rowid).
        conn.execute(
            "INSERT INTO run_index (run_id, session, state, state_changed_ms) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET state = excluded.state,
                 state_changed_ms = excluded.state_changed_ms
             WHERE run_index.state IN ('active', 'paused')",
            params![run, session.to_string(), state, ts],
        )
        .unwrap();
    }

    #[test]
    fn the_run_index_follows_new_facts_and_run_states_like_the_grouping_query() {
        let conn = store();
        conn.execute_batch(
            "CREATE TABLE run_index (run_id TEXT PRIMARY KEY, session TEXT NOT NULL,
                                     state TEXT NOT NULL, state_changed_ms INTEGER);",
        )
        .unwrap();
        let usage = serde_json::json!({"input_tokens": 1});
        for (index, name) in ["a", "b", "c", "d"].iter().enumerate() {
            let ts = 1_000 + index as i64;
            insert(
                &conn,
                &format!("f-{name}"),
                &format!("r-{name}"),
                &identity(name),
                ts,
                usage.clone(),
            );
            run(
                &conn,
                &format!("r-{name}"),
                &identity(name),
                "completed",
                ts,
            );
        }
        run(&conn, "r-run", &identity("running"), "active", 500);
        run(&conn, "r-pause", &identity("paused"), "paused", 600);

        let mut index = broca_run_index::BrocaRunIndex::default();
        let start = std::time::Instant::now();
        index.refresh(&conn, start).unwrap();
        for limit in [2, 10] {
            assert_eq!(index_list(&mut index, limit), reference_list(&conn, limit));
        }

        // A new fact, the running run finishing, the paused run resuming, a
        // new run starting and a fact without a time.
        insert(&conn, "f-b2", "r-b2", &identity("b"), 5_000, usage.clone());
        run(&conn, "r-run", &identity("running"), "completed", 5_100);
        insert(
            &conn,
            "f-run",
            "r-run",
            &identity("running"),
            5_100,
            usage.clone(),
        );
        run(&conn, "r-pause", &identity("paused"), "active", 5_200);
        run(&conn, "r-new", &identity("new"), "active", 5_300);
        conn.execute(
            "INSERT INTO export_facts (fact_id, run_id, segment_json) VALUES ('f-x', 'r-x', ?1)",
            params![serde_json::json!({"session": identity("timeless")}).to_string()],
        )
        .unwrap();
        index
            .refresh(&conn, start + std::time::Duration::from_secs(1))
            .unwrap();
        for limit in [1, 3, 10] {
            assert_eq!(index_list(&mut index, limit), reference_list(&conn, limit));
        }
        assert_eq!(index.run_ids(&identity("b").to_string()), ["r-b", "r-b2"]);
    }

    #[test]
    fn run_totals_through_the_run_index_match_the_full_filter() {
        let (conn, id) = two_run_session();
        let mut index = broca_run_index::BrocaRunIndex::default();
        index.refresh(&conn, std::time::Instant::now()).unwrap();
        let run_ids = index.run_ids(&id);
        assert_eq!(run_ids, ["r1", "r2"]);
        let indexed = load_broca_run_totals(&conn, &id, Some(&run_ids)).unwrap();
        let filtered = load_broca_run_totals(&conn, &id, None).unwrap();
        assert_eq!(format!("{indexed:?}"), format!("{filtered:?}"));
        assert_eq!(indexed.len(), 2);
        // A run id of another session never leaks into this one.
        let other = load_broca_run_totals(&conn, &id, Some(&["elsewhere".to_owned()])).unwrap();
        assert!(other.is_empty());
    }

    fn pages_read(conn: &Connection) -> i64 {
        let (mut current, mut high) = (0, 0);
        unsafe {
            rusqlite::ffi::sqlite3_db_status(
                conn.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
                &mut current,
                &mut high,
                1,
            );
        }
        i64::from(current)
    }

    #[test]
    fn a_poll_reads_only_what_the_run_index_gained() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run-index.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "CREATE TABLE export_facts (export_seq INTEGER PRIMARY KEY AUTOINCREMENT,
                     fact_id TEXT NOT NULL UNIQUE, run_id TEXT NOT NULL, segment_json TEXT NOT NULL);
                 CREATE INDEX export_facts_run_id ON export_facts(run_id);
                 CREATE TABLE run_index (run_id TEXT PRIMARY KEY, session TEXT NOT NULL,
                     state TEXT NOT NULL, usage_json TEXT, state_changed_ms INTEGER);",
            )
            .unwrap();
        let padding = "p".repeat(2_000);
        for index in 0..2_000 {
            let session = identity(&format!("s{}", index % 200));
            let segment = serde_json::json!({"session": session, "occurred_at_ms": index,
                                             "usage": {"input_tokens": 1}, "padding": padding});
            writer
                .execute(
                    "INSERT INTO export_facts (fact_id, run_id, segment_json) VALUES (?1, ?2, ?3)",
                    params![
                        format!("f{index}"),
                        format!("r{index}"),
                        segment.to_string()
                    ],
                )
                .unwrap();
            writer
                .execute(
                    "INSERT INTO run_index (run_id, session, state, usage_json, state_changed_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        format!("r{index}"),
                        session.to_string(),
                        if index % 500 == 0 {
                            "active"
                        } else {
                            "completed"
                        },
                        padding,
                        index
                    ],
                )
                .unwrap();
        }
        let mut index = broca_run_index::BrocaRunIndex::default();
        let start = std::time::Instant::now();
        let first = open_broca_store(&path).unwrap();
        index.refresh(&first, start).unwrap();
        let full = pages_read(&first);
        assert!(full > 1_000, "the first refresh reads every fact: {full}");

        // Each poll opens a fresh connection, as production does.
        insert(
            &writer,
            "f-new",
            "r-new",
            &identity("s7"),
            9_999,
            serde_json::json!({}),
        );
        let poll = open_broca_store(&path).unwrap();
        index
            .refresh(&poll, start + std::time::Duration::from_secs(1))
            .unwrap();
        let delta = pages_read(&poll);
        assert!(
            delta * 20 < full,
            "a one-fact poll read {delta} pages, a full read {full}"
        );
        assert_eq!(index.list(1)[0].identity, identity("s7").to_string());
    }

    /// Writes `bytes` as the session's live WAL under `root`, last modified
    /// at `modified_ms`.
    fn write_live_wal(root: &Path, identity: &serde_json::Value, bytes: &[u8], modified_ms: u64) {
        let identity = broca_wal::SessionIdentity::from_json(&identity.to_string()).unwrap();
        let dir = root.join("wal");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.wal", identity.addr()));
        std::fs::write(&path, bytes).unwrap();
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_millis(modified_ms);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    /// A gather session is listed the moment its run starts, while its WAL
    /// holds no finished step yet. The run's index row keeps its start time
    /// until the run ends, so the listed activity must follow the WAL as
    /// steps are appended: the Cache tab refetches a session's steps only
    /// when that activity moves, and otherwise showed `0 events` for the
    /// whole run.
    #[test]
    fn a_running_gather_session_is_dated_by_its_wal_and_shows_its_steps() {
        let started: i64 = 1_790_597_628_357;
        let conn = store();
        conn.execute_batch(
            "CREATE TABLE run_index (run_id TEXT PRIMARY KEY, session TEXT NOT NULL,
                                     state TEXT NOT NULL, state_changed_ms INTEGER);",
        )
        .unwrap();
        let gather = identity("alfonso:gather-test");
        let gather_id = gather.to_string();
        conn.execute(
            "INSERT INTO run_index (run_id, session, state, state_changed_ms)
             VALUES ('g1', ?1, 'active', ?2)",
            params![gather.to_string(), started],
        )
        .unwrap();
        // Two finished sessions newer than the gather's start: with a limit
        // of 2 the gather only makes the list once its WAL dates it.
        let usage = serde_json::json!({"input_tokens": 1, "cached_input_tokens": 0});
        insert(
            &conn,
            "f1",
            "r1",
            &identity("alfonso:bg_a"),
            started + 10_000,
            usage.clone(),
        );
        insert(
            &conn,
            "f2",
            "r2",
            &identity("alfonso:bg_b"),
            started + 20_000,
            usage,
        );
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let started_ms = started as u64;

        // Just after run_started: no step has finished yet.
        write_live_wal(
            root,
            &gather,
            &broca_wal::tests::gather_wal("g1", started_ms, &[], false),
            started_ms + 5,
        );
        let listed = load_broca_cache_sessions_from_conn(&conn, Some(root), 10).unwrap();
        let row = listed
            .iter()
            .find(|row| row.session_id == gather_id)
            .unwrap();
        assert_eq!(row.last_activity_ms, started + 5);
        let first_seen = row.last_activity_ms;

        // Three model steps later.
        let steps = [
            (started_ms + 5_700, 6_026, 0),
            (started_ms + 12_100, 930, 5_632),
            (started_ms + 24_500, 4_042, 5_632),
        ];
        let written = started_ms + 25_000;
        write_live_wal(
            root,
            &gather,
            &broca_wal::tests::gather_wal("g1", started_ms, &steps, false),
            written,
        );
        let listed = load_broca_cache_sessions_from_conn(&conn, Some(root), 2).unwrap();
        let titles: Vec<_> = listed
            .iter()
            .map(|row| row.title.as_deref().unwrap())
            .collect();
        assert_eq!(titles, ["alfonso:gather-test", "alfonso:bg_b"]);
        assert_eq!(listed[0].last_activity_ms, written as i64);
        assert!(listed[0].last_activity_ms > first_seen);

        // The refetch that activity change triggers finds every step.
        let wal_runs = broca_wal::WalCache::default().session_runs(
            root,
            &broca_wal::SessionIdentity::from_json(&gather.to_string()).unwrap(),
        );
        let events = build_db_cache_events(
            load_broca_cache_events_from_conn(
                &conn,
                &gather.to_string(),
                wal_runs.as_deref(),
                None,
                None,
            )
            .unwrap(),
            false,
        );
        assert_eq!(ids(&events), ["g1#1", "g1#2", "g1#3"]);
        assert!(events
            .iter()
            .all(|event| event.cache_reported && !event.cache_write_reported));
        assert_eq!(events[1].cache_read, 5_632);

        // Without a WAL (or a state root) the run keeps its start time.
        let listed = load_broca_cache_sessions_from_conn(&conn, None, 10).unwrap();
        let row = listed
            .iter()
            .find(|row| row.session_id == gather_id)
            .unwrap();
        assert_eq!(row.last_activity_ms, started);
    }

    /// A Broca step's fill is its prompt over the context window its run was
    /// admitted with (`run_started.config.context_limit`, the caller's
    /// override or the catalog's window). Without it the timeline fell back
    /// to the largest prompt in view, so every session's biggest step read
    /// 100% full: a 90k prompt in a 1.05M window showed as a full window.
    /// The run here is a mason run Broca paused for a restart and resumed;
    /// every step after the resume must be shown too.
    #[test]
    fn broca_steps_are_scaled_by_the_runs_frozen_context_window() {
        let dir = tempfile::tempdir().unwrap();
        let session = serde_json::json!({"project_root": "/work", "harness": "broca",
                                         "session": "alfonso:bg_mason"});
        write_live_wal(
            dir.path(),
            &session,
            &broca_wal::tests::restart_resumed_wal(),
            2_100,
        );
        let runs = broca_wal::WalCache::default()
            .session_runs(
                dir.path(),
                &broca_wal::SessionIdentity::from_json(&session.to_string()).unwrap(),
            )
            .unwrap();
        let events = build_db_cache_events(
            load_broca_cache_events_from_conn(
                &store(),
                &session.to_string(),
                Some(&runs),
                None,
                None,
            )
            .unwrap(),
            false,
        );
        for event in &events {
            assert_eq!(event.context_limit, 1_050_000, "{}", event.message_id);
            assert!(!event.context_limit_estimated, "{}", event.message_id);
        }
        assert_eq!(
            ids(&events),
            [
                "run-sid-restart#1",
                "run-sid-restart#2",
                "run-sid-restart#3"
            ]
        );
        // Fill counts fresh input, cache reads and cache writes.
        let last = events.last().unwrap();
        assert_eq!(
            last.input_tokens + last.cache_read + last.cache_write,
            90_085
        );
    }

    #[test]
    fn every_broca_session_is_listed_and_managed() {
        let conn = store();
        let usage = serde_json::json!({"input_tokens": 1, "cached_input_tokens": 0});
        for (fact, session, ts) in [
            ("f1", "mc-historian:one", 1_000),
            ("f2", "alfonso:bg_mason", 2_000),
            ("f3", "alfonso:gather-x", 3_000),
            ("f4", "prefrontal:head", 4_000),
        ] {
            insert(&conn, fact, fact, &identity(session), ts, usage.clone());
        }
        let sessions = load_broca_cache_sessions_from_conn(&conn, None, 10).unwrap();
        let titles: Vec<_> = sessions.iter().filter_map(|s| s.title.as_deref()).collect();
        assert_eq!(
            titles,
            [
                "prefrontal:head",
                "alfonso:gather-x",
                "alfonso:bg_mason",
                "mc-historian:one"
            ]
        );
        let none = HashSet::new();
        for session in &sessions {
            assert!(is_managed_cache_session(
                Harness::Broca,
                &session.session_id,
                &none
            ));
        }
        assert_eq!(
            load_broca_cache_sessions_from_conn(&conn, None, 2)
                .unwrap()
                .len(),
            2
        );
    }

    /// A Broca run in progress whose second step reports about 36k fewer
    /// prompt tokens than its first (DeepSeek drops its retained thinking
    /// from `prompt_tokens` when a new turn starts). Neither step reads the
    /// cache, so the drop is the only thing that can attach a cause. Each
    /// step's sent request size is `request_lens`.
    fn broca_drop_session(
        name: &str,
        request_lens: (Option<i64>, Option<i64>),
    ) -> (Connection, String, Vec<broca_wal::WalRun>) {
        let conn = store();
        let session = identity(name).to_string();
        let mut first = wal_step(
            1,
            Some(2_010),
            "deepseek-flash",
            step_usage(138_083, Some(0), None),
        );
        first.request_body_len = request_lens.0;
        let mut second = wal_step(
            2,
            Some(2_020),
            "deepseek-flash",
            step_usage(102_299, Some(0), None),
        );
        second.request_body_len = request_lens.1;
        let mut run = wal_run("r1", 2_000, vec![first, second]);
        run.finished = false;
        (conn, session, vec![run])
    }

    /// Events for the session with causes enriched and a recorded Magic
    /// Context decision on the dropped step, and `mc_state` standing in for
    /// store.db.
    fn broca_drop_events(
        conn: &Connection,
        session: &str,
        runs: &[broca_wal::WalRun],
        mc_state: HashSet<(Harness, String)>,
    ) -> Vec<DbCacheEvent> {
        let rows =
            load_broca_cache_events_from_conn(conn, session, Some(runs), None, None).unwrap();
        let decisions = HashMap::from([(
            (Harness::Broca, session.to_string(), "r1#2".to_string()),
            TransformDecisionCause {
                decision: "execute".to_string(),
                materialize_reason: Some("m1_delta".to_string()),
                emergency: false,
            },
        )]);
        build_db_cache_events_with_overrides(
            rows,
            true,
            Some(decisions),
            Some(HashSet::new()),
            Some(HashMap::new()),
            Some(mc_state),
        )
    }

    #[test]
    fn broca_drop_without_mc_state_gets_no_magic_context_cause() {
        let (conn, session, runs) = broca_drop_session("alfonso:bg_mason", (None, None));
        let events = broca_drop_events(&conn, &session, &runs, HashSet::new());
        assert_eq!(ids(&events), ["r1#1", "r1#2"]);
        let dropped = &events[1];
        assert!(dropped.is_drop);
        assert!(!dropped.context_reduced_by_mc);
        assert_eq!(dropped.cause, None);
        assert_eq!(dropped.drop_request_size, None);
        // The Cache list still shows the session by default.
        assert!(is_managed_cache_session(
            Harness::Broca,
            &session,
            &HashSet::new()
        ));
    }

    #[test]
    fn broca_drop_with_mc_state_keeps_the_magic_context_cause() {
        let (conn, session, runs) = broca_drop_session("alfonso:bg_mason", (None, None));
        let mc_state = HashSet::from([(Harness::Broca, session.clone())]);
        let events = broca_drop_events(&conn, &session, &runs, mc_state.clone());
        let dropped = &events[1];
        assert!(dropped.is_drop);
        assert!(dropped.context_reduced_by_mc);
        assert_eq!(dropped.cause.as_deref(), Some("M1 delta"));
        assert!(is_managed_cache_session(
            Harness::Broca,
            &session,
            &mc_state
        ));
    }

    #[test]
    fn broca_drop_compares_the_sent_request_sizes() {
        // Request bytes from the real case: the request grew while the
        // provider counted 36k fewer prompt tokens.
        for (lens, expected) in [
            (
                (Some(378_960), Some(382_956)),
                Some(DropRequestSize::NotSmaller),
            ),
            (
                (Some(382_956), Some(382_956)),
                Some(DropRequestSize::NotSmaller),
            ),
            (
                (Some(382_956), Some(250_000)),
                Some(DropRequestSize::Smaller),
            ),
            ((None, Some(382_956)), None),
            ((Some(378_960), None), None),
        ] {
            let (conn, session, runs) = broca_drop_session("alfonso:bg_mason", lens);
            let events = broca_drop_events(&conn, &session, &runs, HashSet::new());
            assert!(events[1].is_drop, "{lens:?}");
            assert_eq!(events[1].drop_request_size, expected, "{lens:?}");
            let json = serde_json::to_value(&events[1]).unwrap();
            assert!(json.get("request_body_len").is_none());
        }
        // Steps that did not drop say nothing about the request size.
        let (conn, session, runs) =
            broca_drop_session("alfonso:bg_mason", (Some(378_960), Some(382_956)));
        let events = broca_drop_events(&conn, &session, &runs, HashSet::new());
        assert_eq!(events[0].drop_request_size, None);
        assert_eq!(
            serde_json::to_value(&events[1]).unwrap()["drop_request_size"],
            "not_smaller"
        );
    }
}

#[cfg(test)]
mod converted_opencode_store_tests {
    use super::*;

    fn fixture(v1: bool, v2: bool) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE project (id TEXT PRIMARY KEY, name TEXT, worktree TEXT NOT NULL);
            INSERT INTO project VALUES ('p', 'converted', '/tmp/converted');",
        )
        .unwrap();
        if v1 {
            conn.execute_batch("CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
                title TEXT NOT NULL, directory TEXT NOT NULL, time_updated INTEGER NOT NULL,
                time_archived INTEGER, parent_id TEXT);
                CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL, data TEXT NOT NULL);
                CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL,
                session_id TEXT NOT NULL, time_created INTEGER NOT NULL, data TEXT NOT NULL);
                INSERT INTO session VALUES ('old', 'p', 'old v1', '/tmp/converted', 100, NULL, NULL);
                INSERT INTO session VALUES ('shared', 'p', 'shared v1', '/tmp/converted', 100, NULL, NULL);
                INSERT INTO message VALUES ('m_old', 'old', 100, '{\"role\":\"assistant\",\"tokens\":{\"total\":2}}');
                INSERT INTO message VALUES ('m_shared', 'shared', 100, '{\"role\":\"assistant\",\"tokens\":{\"total\":2}}');
                INSERT INTO part VALUES ('part_old','m_old','old',100,'{\"type\":\"text\",\"text\":\"legacy\"}');").unwrap();
        }
        if v2 {
            // A converted database retains the legacy tables and copies session
            // IDs into session_v2. Here `old` has no matching V2 row, while
            // `shared` does, so both ownership paths remain observable.
            conn.execute_batch("CREATE TABLE session_v2 (id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
                title TEXT, directory TEXT NOT NULL, time_updated INTEGER NOT NULL,
                time_archived INTEGER, parent_id TEXT);
                CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                type TEXT NOT NULL, seq INTEGER NOT NULL, time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL, data TEXT NOT NULL);
                INSERT INTO session_v2 VALUES ('shared','p','shared v2','/tmp/converted',200,NULL,NULL);
                INSERT INTO session_v2 VALUES ('new','p','new v2','/tmp/converted',300,NULL,NULL);
                INSERT INTO session_message VALUES ('m2','new','assistant',1,300,300,
                    '{\"role\":\"assistant\",\"tokens\":{\"input\":3,\"output\":2,\"cache\":{\"read\":1,\"write\":1}},\"content\":\"v2\"}');").unwrap();
        }
        conn
    }

    #[test]
    fn converted_store_merges_new_old_and_shared_sessions_with_v2_ownership() {
        let conn = fixture(true, true);
        let resolved = resolve_opencode_sessions(&conn).unwrap();
        assert_eq!(
            resolved.generations,
            vec![OpenCodeStoreGeneration::V1, OpenCodeStoreGeneration::V2]
        );
        assert_eq!(resolved.owners.len(), 3);
        assert_eq!(resolved.owner("old"), Some(OpenCodeStoreGeneration::V1));
        assert_eq!(resolved.owner("shared"), Some(OpenCodeStoreGeneration::V2));
        assert_eq!(resolved.owner("new"), Some(OpenCodeStoreGeneration::V2));
        let mut env = crate::test_env::EnvGuard::new();
        let root = tempfile::tempdir().unwrap();
        env.set("XDG_DATA_HOME", root.path());
        env.set("XDG_CONFIG_HOME", root.path());
        env.set("XDG_STATE_HOME", root.path());
        env.set("XDG_RUNTIME_DIR", root.path());
        env.set("MAGIC_CONTEXT_STORAGE_DIR", root.path());
        env.set("OPENCODE_DB", root.path().join("opencode.db"));
        let rows: Vec<_> = resolved
            .generations
            .iter()
            .flat_map(|&generation| {
                list_opencode_sessions_for_generation(
                    &conn,
                    &resolved,
                    generation,
                    &SessionFilter::default(),
                )
            })
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows.iter()
                .find(|row| row.session_id == "shared")
                .unwrap()
                .title,
            "shared v2"
        );
        assert_eq!(
            rows.iter()
                .find(|row| row.session_id == "new")
                .unwrap()
                .harness,
            Harness::Opencode2
        );
        let cache_rows: Vec<_> = resolved
            .generations
            .iter()
            .flat_map(|&generation| {
                load_recent_opencode_cache_sessions_from_conn(
                    &conn,
                    generation,
                    10,
                    &HashSet::new(),
                )
                .into_iter()
                .filter(|row| resolved.owns(&row.session_id, generation))
                .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(cache_rows.len(), 2);
        assert!(cache_rows.iter().any(|row| row.session_id == "new"));
        let messages =
            load_opencode_messages(&conn, resolved.owner("new").unwrap(), "new").unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_id, "m2");
        let cache = get_opencode_session_cache_events_from_conn(
            &conn,
            resolved.owner("new").unwrap(),
            "new",
            None,
            None,
        );
        assert_eq!(cache.len(), 1);
        assert_eq!(cache[0].harness, Harness::Opencode2);
    }

    #[test]
    fn pure_generations_keep_their_original_owners_and_message_sources() {
        let v1 = fixture(true, false);
        let v2 = fixture(false, true);
        let first = resolve_opencode_sessions(&v1).unwrap();
        let second = resolve_opencode_sessions(&v2).unwrap();
        assert_eq!(first.generations, vec![OpenCodeStoreGeneration::V1]);
        assert_eq!(second.generations, vec![OpenCodeStoreGeneration::V2]);
        assert_eq!(first.owner("old"), Some(OpenCodeStoreGeneration::V1));
        assert_eq!(second.owner("new"), Some(OpenCodeStoreGeneration::V2));
        assert_eq!(
            load_opencode_messages(&v1, OpenCodeStoreGeneration::V1, "old").unwrap()[0]
                .text_preview,
            "legacy"
        );
        assert_eq!(
            load_opencode_messages(&v2, OpenCodeStoreGeneration::V2, "new")
                .unwrap()
                .len(),
            1
        );
    }
}
