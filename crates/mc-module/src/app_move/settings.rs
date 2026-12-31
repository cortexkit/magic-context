//! Read the standalone plugin's authored settings without loading or migrating it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use cortexkit_role_compaction::wire::Refusal;
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::old_plugin::{self, Project};

use super::engine::Engine;
use super::operations::ready;
use super::state;
use super::wire::{App, Settings};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_PROJECT_FILES: usize = 2000;
const JSONC: &str = "magic-context.jsonc";

#[derive(Default)]
pub(super) struct UserPaths {
    shared: Option<PathBuf>,
    opencode: Option<PathBuf>,
    pi: Option<PathBuf>,
}

impl UserPaths {
    pub(super) fn new(home: Option<&Path>, xdg: Option<PathBuf>) -> Self {
        let config = xdg
            .filter(|path| path.is_absolute())
            .or_else(|| home.map(|home| home.join(".config")));
        Self {
            shared: config.as_ref().map(|dir| dir.join("cortexkit")),
            opencode: config.as_ref().map(|dir| dir.join("opencode")),
            pi: home.map(|dir| dir.join(".pi").join("agent")),
        }
    }

    fn legacy(&self, app: App) -> Option<&Path> {
        match app {
            App::Opencode2 => self.opencode.as_deref(),
            App::Pi => self.pi.as_deref(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Unreadable {
    NotJson,
    NoAccess,
}

fn first_file(dir: Option<&Path>) -> Result<Option<Value>, Value> {
    for path in dir
        .into_iter()
        .flat_map(|dir| [dir.join(JSONC), dir.join("magic-context.json")])
    {
        match read(&path) {
            Ok(Some(user)) => return Ok(Some(user)),
            Ok(None) => (),
            Err(reason) => {
                return Err(json!({"report": null, "unreadable": {
                    "file": path.to_string_lossy(), "reason": reason
                }}))
            }
        }
    }
    Ok(None)
}

fn read(path: &Path) -> Result<Option<Value>, Unreadable> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(_) => return Err(Unreadable::NoAccess),
    };
    if !metadata.is_file() {
        return Err(Unreadable::NoAccess);
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(Unreadable::NotJson);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    // Follow symlinks, but don't wait for a writer if the path becomes a FIFO
    // between checking it and opening it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| Unreadable::NoAccess)?;
    if !file.metadata().map_err(|_| Unreadable::NoAccess)?.is_file() {
        return Err(Unreadable::NoAccess);
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Unreadable::NoAccess)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(Unreadable::NotJson);
    }
    std::str::from_utf8(&bytes)
        .ok()
        .and_then(old_plugin::parse_document)
        .map(Some)
        .ok_or(Unreadable::NotJson)
}

impl Engine {
    pub(super) fn settings(&self, request: Settings) -> Result<Value, Refusal> {
        let folders = match request.move_id {
            Some(id) => move_folders(&self.db.path, &id)?,
            None => Vec::new(),
        };
        #[cfg(not(test))]
        let paths = UserPaths::new(
            std::env::home_dir().as_deref(),
            std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        );
        #[cfg(test)]
        let paths = &self.settings_paths;
        // The daemon cannot know the app process's MAGIC_CONTEXT_CONFIG_PATH.
        // The installer may already have written magic-context.module.jsonc;
        // only the standalone plugin's filenames belong in this report.
        let shared = match first_file(paths.shared.as_deref()) {
            Ok(file) => file,
            Err(answer) => return Ok(answer),
        };
        let mut files = Vec::new();
        for app in &request.apps {
            let file = if shared.is_none() {
                match first_file(paths.legacy(*app)) {
                    Ok(file) => file,
                    Err(answer) => return Ok(answer),
                }
            } else {
                None
            };
            let app = match app {
                App::Opencode2 => old_plugin::App::Opencode2,
                App::Pi => old_plugin::App::Pi,
            };
            files.push((app, file));
        }
        Ok(report(shared.as_ref(), &files, &folders).map_or_else(
            || json!({"report": null}),
            |report| answer(report, &folders),
        ))
    }
}

fn move_folders(path: &Path, id: &str) -> Result<Vec<(String, String)>, Refusal> {
    let mut conn = state::read(path).map_err(super::database)?;
    let tx = conn.transaction().map_err(super::database)?;
    let record = state::require(&tx, id)?;
    if !matches!(record.state(), "switched" | "went_back") {
        ready(record.state())?;
    }
    // Both project copies and chat-only copies can have a project receipt.
    // Take one snapshot so a concurrent second look cannot change its folders.
    // A recheck keeps old folder-to-project mappings for cleanup. Read settings
    // only for folders still part of the move.
    let mut query = tx.prepare(
        "WITH folders(folder, project_id) AS (
           SELECT j.key, CASE j.type WHEN 'object' THEN json_extract(j.value, '$.project.project') END
             FROM app_move_units u, json_each(u.target) j, json_each(u.counts, '$.folders') f
            WHERE u.move_id=?1 AND u.kind='project' AND j.key=f.value
           UNION
           SELECT json_extract(counts,'$.ensured_folder'), json_extract(counts,'$.project.project.project')
             FROM app_move_units WHERE move_id=?1 AND kind='chat' AND NOT coalesce(json_extract(counts,'$.vanished'),0)
         )
         SELECT folder, project_id FROM folders WHERE folder IS NOT NULL AND project_id IS NOT NULL
         ORDER BY folder, project_id",
    ).map_err(super::database)?;
    let rows = query
        .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(super::database)?;
    let folders: Vec<(String, String)> = rows
        .collect::<rusqlite::Result<_>>()
        .map_err(super::database)?;
    Ok(folders
        .into_iter()
        .filter(|(folder, _)| Path::new(folder).is_absolute())
        .collect())
}

fn answer(report: old_plugin::Report, folders: &[(String, String)]) -> Value {
    let named: BTreeSet<_> = report
        .choices
        .projects
        .iter()
        .map(|choice| choice.project_id.as_str())
        .chain(report.plugin.iter().flat_map(|plugin| {
            plugin
                .projects
                .iter()
                .map(|project| project.project_id.as_str())
        }))
        .chain(
            report
                .choices
                .left
                .iter()
                .chain(&report.left)
                .filter_map(|left| left.project_id.as_deref()),
        )
        .collect();
    let mut by_project = BTreeMap::<_, BTreeSet<_>>::new();
    // Keep every recorded folder of a named project, not just folders with
    // a settings contribution. Paths belong beside the portable report.
    for (folder, id) in folders {
        if named.contains(id.as_str()) {
            by_project.entry(id).or_default().insert(folder);
        }
    }
    let mut answer = json!({"report": report});
    if !by_project.is_empty() {
        answer["projects"] = json!(by_project
            .into_iter()
            .map(|(id, folders)| { json!({"project_id": id, "folders": folders}) })
            .collect::<Vec<_>>());
    }
    answer
}

fn report(
    shared: Option<&Value>,
    users: &[(old_plugin::App, Option<Value>)],
    folders: &[(String, String)],
) -> Option<old_plugin::Report> {
    let mut files = Vec::new();
    let mut unreadable = Vec::new();
    for (folder, id) in folders.iter().take(MAX_PROJECT_FILES) {
        match read(&Path::new(folder).join(".cortexkit").join(JSONC)) {
            Ok(Some(settings)) => files.push((folder, id, settings)),
            Ok(None) => (),
            Err(_) => unreadable.push(id),
        }
    }
    if shared.is_none()
        && users.iter().all(|(_, file)| file.is_none())
        && files.is_empty()
        && unreadable.is_empty()
    {
        return None;
    }
    let projects: Vec<_> = files
        .iter()
        .map(|(folder, id, settings)| Project {
            folder,
            project_id: Some(id),
            settings,
        })
        .collect();
    let mut report = if let Some(user) = shared {
        let requested: Vec<_> = users.iter().map(|(app, _)| *app).collect();
        old_plugin::report_for_apps(user, &projects, &requested)
    } else {
        let users: Vec<_> = users
            .iter()
            .map(|(app, file)| (*app, file.as_ref()))
            .collect();
        old_plugin::report_for_app_files(&users, &projects)
    };
    for id in unreadable {
        report.leave_unreadable_project(id);
    }
    Some(report)
}
