//! The projects of a 0.49 store that still have memories or notes to bring
//! over, for `import.projects`.
//!
//! The store names a project only by its key: the root commit of its
//! repository, or a hash of its folder's path. The folder is found through
//! the chats. The store says which key each chat had, the runners' listings
//! and OpenCode's own database say where each chat ran, and a chat's folder is
//! offered only when it still has that key today.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{Connection, OpenFlags};

use super::harness_map::stored_harnesses;
use super::old_store::{self, OldStoreRead};
use super::scan::{self, ChatFolder, Feeds, ListingPages};
use super::wire::{LeftToBring, OldProject, OldProjectWithoutFolder, ProjectsReply, StoreState};
use crate::context_db::ContextDb;
use crate::legacy_projects::{is_legacy_key, key};

const MAX_PROJECTS: usize = 500;
const MAX_FOLDERS: usize = 50;

/// How many git processes one request may run at the same time.
const GIT_AT_ONCE: usize = 8;

/// How many different checkouts git is asked about while looking for one
/// project's folder. Folders that are gone, or that are visibly not in a
/// checkout, need no git and don't count. When the checkout that has the key
/// is a linked worktree, git is asked once more, about its main checkout.
const CHECKOUTS_ASKED: usize = 3;

/// A folder's key from git, or why git gave none.
type GitKey<'a> = dyn Fn(&Path) -> Result<String, String> + Sync + 'a;

pub async fn projects(
    pages: &dyn ListingPages,
    old_store_path: &Path,
    module: Arc<ContextDb>,
) -> Result<ProjectsReply, Refusal> {
    let feeds = Feeds::fetch(pages).await;
    let old_store_path = old_store_path.to_owned();
    let reply = tokio::task::spawn_blocking(move || {
        find(&feeds, &old_store_path, &module, &|folder| {
            key::with_git(folder, key::GIT_TIMEOUT)
        })
    })
    .await
    .map_err(scan::internal)??;
    log_answer(&reply);
    Ok(reply)
}

/// The log is the only record of what the app was told, so it needs a line
/// for every answer, an empty one too. Logs get sent with problem reports,
/// so the line has counts only: a folder or project key could name a person.
fn log_answer(reply: &ProjectsReply) {
    let (mut missing, mut unreachable) = (HashSet::new(), HashSet::new());
    // Two projects can name the same folder, which counts once.
    for project in &reply.projects {
        missing.extend(&project.missing_folders);
        unreachable.extend(&project.unreachable_folders);
    }
    for project in &reply.projects_without_folder {
        missing.extend(&project.missing_folders);
        unreachable.extend(&project.unreachable_folders);
    }
    tracing::info!(
        projects = reply.projects.len(),
        projects_without_folder = reply.projects_without_folder.len(),
        missing_folders = missing.len(),
        unreachable_folders = unreachable.len(),
        "ck-mc: import: listed the old projects with something left to bring over"
    );
}

fn find(
    feeds: &Feeds,
    old_store_path: &Path,
    module: &ContextDb,
    git_key: &GitKey<'_>,
) -> Result<ProjectsReply, Refusal> {
    let now = crate::memory_writes::now_ms();
    let read = old_store::read_listing(old_store_path, module, |conn| Old::read(conn, now))
        .map_err(|old_store::Busy| scan::busy())?;
    let mut reply = ProjectsReply {
        store: read.status(),
        listings: feeds.status(),
        projects: Vec::new(),
        projects_without_folder: Vec::new(),
        without_folder: LeftToBring::default(),
        truncated: false,
    };
    let old = match read {
        OldStoreRead::Plugin { value: Ok(old), .. } => old,
        OldStoreRead::Plugin {
            value: Err(error), ..
        } => {
            if scan::is_busy(&error) {
                return Err(scan::busy());
            }
            scan::log_unreadable(&error);
            reply.store.state = StoreState::Unreadable;
            return Ok(reply);
        }
        OldStoreRead::None | OldStoreRead::Unreadable { .. } => return Ok(reply),
    };

    let Old { rows, bindings } = old;
    let left = left_to_bring(&rows, module).map_err(|error| {
        if scan::is_busy(&error) {
            scan::busy()
        } else {
            scan::internal(error)
        }
    })?;
    if left.is_empty() {
        return Ok(reply);
    }
    let mut chats = Chats::new(&bindings, &left);
    for chat in feeds.chats() {
        chats.add(&chat);
    }
    if let Some(file) = feeds.opencode_file() {
        for (session, folder, updated_ms) in opencode1_chats(file) {
            chats.add(&ChatFolder {
                // Listings name OpenCode only this way, and the harness map
                // covers the chats of both versions under it.
                harness: "opencode2",
                session: &session,
                folder: &folder,
                updated_ms,
            });
        }
    }

    let used: Vec<_> = left
        .iter()
        .map(|(key, counts)| (*key, *counts, chats.take(key)))
        .collect();
    let folders = find_folders(&used, git_key);
    let mut without = Vec::new();
    for ((key, counts, chats), folder) in used.into_iter().zip(folders) {
        match folder {
            Some(folder) => reply.projects.push(OldProject {
                id: key.to_owned(),
                folders: with_folder(chats.folders, &folder),
                missing_folders: Vec::new(),
                unreachable_folders: Vec::new(),
                folder,
                memories: counts.memories,
                notes: counts.notes,
                last_used_ms: chats.last_used_ms,
            }),
            None => {
                reply.without_folder.memories += counts.memories;
                reply.without_folder.notes += counts.notes;
                let mut folders = chats.folders;
                folders.truncate(MAX_FOLDERS);
                without.push(OldProjectWithoutFolder {
                    id: key.to_owned(),
                    folders,
                    missing_folders: Vec::new(),
                    unreachable_folders: Vec::new(),
                    memories: counts.memories,
                    notes: counts.notes,
                    last_used_ms: chats.last_used_ms,
                });
            }
        }
    }
    reply.projects.sort_unstable_by(|a, b| {
        (Reverse(a.last_used_ms), &a.folder, &a.id).cmp(&(
            Reverse(b.last_used_ms),
            &b.folder,
            &b.id,
        ))
    });
    without.sort_unstable_by(|a, b| {
        (Reverse(a.last_used_ms), &a.id).cmp(&(Reverse(b.last_used_ms), &b.id))
    });
    let projects_cut = reply.projects.len() > MAX_PROJECTS;
    let without_cut = without.len() > MAX_PROJECTS;
    reply.truncated = projects_cut || without_cut;
    reply.projects.truncate(MAX_PROJECTS);
    without.truncate(MAX_PROJECTS);
    reply.projects_without_folder = without;
    fill_folder_states(&mut reply, &folder_presence);
    Ok(reply)
}

/// The ids of one project's rows that 0.49 still used.
#[derive(Default)]
struct Rows {
    memories: Vec<i64>,
    notes: Vec<i64>,
}

/// Which key a chat had, by the harness the store files it under.
type Bindings = HashMap<String, Vec<(String, String)>>;

/// What is copied out of the 0.49 store in one short transaction. The
/// comparison with this module's own store and the search for folders happen
/// after it ends.
struct Old {
    rows: BTreeMap<String, Rows>,
    bindings: Bindings,
}

impl Old {
    fn read(conn: &Connection, now_ms: i64) -> rusqlite::Result<Self> {
        let mut rows = BTreeMap::<String, Rows>::new();
        let mut memories = conn.prepare(&format!(
            "SELECT project_path, id FROM memories WHERE {MEMORY_IN_USE}"
        ))?;
        let mut found = memories.query([now_ms])?;
        while let Some(row) = found.next()? {
            rows.entry(row.get(0)?)
                .or_default()
                .memories
                .push(row.get(1)?);
        }
        let mut notes = conn.prepare(&format!(
            "SELECT project_path, id FROM notes
              WHERE type IS NOT 'session' AND {NOTE_IN_USE} AND project_path IS NOT NULL"
        ))?;
        let mut found = notes.query([])?;
        while let Some(row) = found.next()? {
            rows.entry(row.get(0)?).or_default().notes.push(row.get(1)?);
        }
        let bindings = read_bindings(conn)?;
        Ok(Self { rows, bindings })
    }
}

/// A 0.49 memory row that an agent was shown: active or permanent, and not
/// expired at `?1`. The plugin had the same conditions in getMemoriesByProject
/// (packages/plugin/src/features/magic-context/memory/storage-memory.ts).
pub(super) const MEMORY_IN_USE: &str =
    "status IN ('active', 'permanent') AND (expires_at IS NULL OR expires_at > ?1)";
/// Dismissing is how 0.49 ends a note; every other status is in use.
pub(super) const NOTE_IN_USE: &str = "status IN ('active', 'pending', 'ready')";

/// How many rows of each key no import has copied. Keys with none are left
/// out. An import into any project counts, because the person has the row,
/// until that project is removed: its removal deletes the origins of the rows
/// it took.
fn left_to_bring<'a>(
    rows: &'a BTreeMap<String, Rows>,
    module: &ContextDb,
) -> rusqlite::Result<BTreeMap<&'a str, LeftToBring>> {
    // A connection of its own: the chats share the module's, and would wait
    // while a large list of origins is read.
    let conn = crate::sqlite_checkpoint::open_context(
        &module.path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let copied = |table: &str| -> rusqlite::Result<HashSet<i64>> {
        conn.prepare(
            "SELECT CAST(source_key AS INTEGER) FROM mc_import_origins WHERE source_table = ?1",
        )?
        .query_map([table], |row| row.get(0))?
        .collect()
    };
    let (memories, notes) = (copied("memories")?, copied("notes")?);
    let left = |ids: &[i64], copied: &HashSet<i64>| {
        ids.iter().filter(|id| !copied.contains(id)).count() as u64
    };
    Ok(rows
        .iter()
        .map(|(key, rows)| {
            let counts = LeftToBring {
                memories: left(&rows.memories, &memories),
                notes: left(&rows.notes, &notes),
            };
            (key.as_str(), counts)
        })
        .filter(|(_, counts)| *counts != LeftToBring::default())
        .collect())
}

/// OpenCode 1's chats with their folder and last use. They are only a way to
/// find folders, so a database that can't be read just adds none.
pub(crate) fn opencode1_chats(file: &Path) -> Vec<(String, String, i64)> {
    old_store::read_database(
        file,
        2,
        |conn| {
            conn.prepare("SELECT id, directory, time_updated FROM session WHERE directory <> ''")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect()
        },
        |_| false,
    )
    .unwrap_or_default()
}

/// An offline move needs every matching folder, not the import preview's
/// recommendation of one checkout. Reuse its session bindings and key probe.
pub(crate) fn move_folders<'a>(
    conn: &Connection,
    keys: impl Iterator<Item = &'a str>,
    places: impl Iterator<Item = ChatFolder<'a>>,
    #[cfg(test)] trust_listed_folders: bool,
) -> rusqlite::Result<BTreeMap<String, Vec<String>>> {
    let bindings = read_bindings(conn)?;
    let left = keys.map(|key| (key, LeftToBring::default())).collect();
    let mut chats = Chats::new(&bindings, &left);
    for chat in places {
        chats.add(&chat);
    }
    let search = Search {
        git_key: &|folder| key::with_git(folder, key::GIT_TIMEOUT),
        asked: Mutex::default(),
    };
    Ok(left
        .keys()
        .map(|&key| {
            let folders = chats
                .take(key)
                .folders
                .into_iter()
                .filter(|name| {
                    #[cfg(test)]
                    if trust_listed_folders {
                        return Path::new(name).is_absolute();
                    }
                    let folder = Path::new(name);
                    is_legacy_key(key)
                        && usable(folder)
                        && folder.is_dir()
                        && search.key_of(folder).as_deref() == Some(key)
                })
                .collect();
            (key.to_owned(), folders)
        })
        .collect())
}

fn read_bindings(conn: &Connection) -> rusqlite::Result<Bindings> {
    let mut bindings = Bindings::new();
    let mut chats =
        conn.prepare("SELECT session_id, harness, project_path FROM session_projects")?;
    let mut found = chats.query([])?;
    while let Some(row) = found.next()? {
        bindings
            .entry(row.get(0)?)
            .or_default()
            .push((row.get(1)?, row.get(2)?));
    }
    Ok(bindings)
}

/// The chats of one key: when the last was used, and their folders with the
/// most recently used first.
struct Used {
    last_used_ms: i64,
    folders: Vec<String>,
}

struct Chats<'a> {
    bindings: &'a Bindings,
    /// For each key with something left, its chats' folders and last use.
    folders: HashMap<&'a str, HashMap<String, i64>>,
}

impl<'a> Chats<'a> {
    fn new(bindings: &'a Bindings, left: &BTreeMap<&'a str, LeftToBring>) -> Self {
        Self {
            bindings,
            folders: left.keys().map(|key| (*key, HashMap::new())).collect(),
        }
    }

    fn add(&mut self, chat: &ChatFolder<'_>) {
        let stored = stored_harnesses(chat.harness).unwrap_or_default();
        for (harness, key) in self.bindings.get(chat.session).into_iter().flatten() {
            if !stored.contains(&harness.as_str()) {
                continue;
            }
            let Some(folders) = self.folders.get_mut(key.as_str()) else {
                continue;
            };
            match folders.get_mut(chat.folder) {
                Some(last) => *last = chat.updated_ms.max(*last),
                None => {
                    folders.insert(chat.folder.to_owned(), chat.updated_ms);
                }
            }
        }
    }

    fn take(&mut self, key: &str) -> Used {
        let mut folders: Vec<_> = self
            .folders
            .remove(key)
            .unwrap_or_default()
            .into_iter()
            .collect();
        folders.sort_unstable_by(|a, b| (Reverse(a.1), &a.0).cmp(&(Reverse(b.1), &b.0)));
        Used {
            last_used_ms: folders.first().map_or(0, |(_, last)| *last),
            folders: folders
                .into_iter()
                .map(|(folder, _)| folder)
                .filter(|folder| !folder.is_empty())
                .collect(),
        }
    }
}

/// The first [`MAX_FOLDERS`] of `folders`, always with `folder` among them.
fn with_folder(mut folders: Vec<String>, folder: &str) -> Vec<String> {
    match folders.iter().position(|named| named == folder) {
        Some(at) if at < MAX_FOLDERS => folders.truncate(MAX_FOLDERS),
        Some(at) => {
            let named = folders.swap_remove(at);
            folders.truncate(MAX_FOLDERS - 1);
            folders.push(named);
        }
        None => {
            folders.truncate(MAX_FOLDERS - 1);
            folders.insert(0, folder.to_owned());
        }
    }
    folders
}

/// A folder for each project, in the order given. Each thread runs one git
/// at a time, so the number of threads bounds the number of git processes.
fn find_folders(
    projects: &[(&str, LeftToBring, Used)],
    git_key: &GitKey<'_>,
) -> Vec<Option<String>> {
    let search = Search {
        git_key,
        asked: Mutex::default(),
    };
    let next = AtomicUsize::new(0);
    let found: Vec<OnceLock<String>> = projects.iter().map(|_| OnceLock::new()).collect();
    std::thread::scope(|scope| {
        for _ in 0..GIT_AT_ONCE.min(projects.len()) {
            scope.spawn(|| {
                crate::thread_protection::protect_or_abort("import project folders");
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some((key, _, chats)) = projects.get(at) else {
                        return;
                    };
                    if let Some(folder) = search.folder(key, &chats.folders) {
                        let _ = found[at].set(folder);
                    }
                }
            });
        }
    });
    found.into_iter().map(OnceLock::into_inner).collect()
}

struct Search<'a> {
    git_key: &'a GitKey<'a>,
    /// What git said about each folder, so that no folder is asked about
    /// twice even when several projects' chats ran in it.
    asked: Mutex<HashMap<PathBuf, Arc<OnceLock<Option<String>>>>>,
}

impl Search<'_> {
    /// The most recently used of `folders` that has `key` today or, for a
    /// chat inside a repository, the top of that repository's main checkout.
    fn folder(&self, key: &str, folders: &[String]) -> Option<String> {
        // Test builds of this module could write the ids that projects have
        // now into an old store. No folder leads to such an id by itself.
        if !is_legacy_key(key) {
            return None;
        }
        let mut asked = BTreeSet::new();
        for name in folders {
            let folder = Path::new(name);
            if !usable(folder) {
                continue;
            }
            let is_path_key = key.starts_with("dir:");
            // A path key comes from the path alone, so a folder with another
            // path can't have it. That spares most folders a look at the disk.
            if is_path_key && key::directory_key(folder) != key || !folder.is_dir() {
                continue;
            }
            let checkout = match key::without_git(folder) {
                key::Probe::Known(known) if known == key => return Some(name.clone()),
                key::Probe::Known(_) => continue,
                key::Probe::NeedsGit if is_path_key => folder.to_owned(),
                key::Probe::NeedsGit => match key::checkout_top(folder) {
                    Some(top) => top,
                    None => continue,
                },
            };
            if asked.contains(&checkout) {
                continue;
            }
            if asked.len() == CHECKOUTS_ASKED {
                return None;
            }
            if self.key_of(&checkout).as_deref() != Some(key) {
                asked.insert(checkout);
                continue;
            }
            if is_path_key {
                return Some(name.clone());
            }
            return Some(
                key::main_checkout(&checkout)
                    .filter(|main| {
                        *main == checkout
                            || usable(main)
                                && main.is_dir()
                                && self.key_of(main).as_deref() == Some(key)
                    })
                    .and_then(|main| spelled_as_in_chats(main, folders))
                    .unwrap_or_else(|| name.clone()),
            );
        }
        None
    }

    /// The folder's key as `import.project` will compute it.
    fn key_of(&self, folder: &Path) -> Option<String> {
        if let key::Probe::Known(key) = key::without_git(folder) {
            return Some(key);
        }
        let answer = Arc::clone(
            self.asked
                .lock()
                .expect("folders asked about")
                .entry(folder.to_owned())
                .or_default(),
        );
        answer.get_or_init(|| (self.git_key)(folder).ok()).clone()
    }
}

/// Whether the folder may be looked at: a full path that isn't on another
/// computer.
fn usable(folder: &Path) -> bool {
    folder.is_absolute() && !key::on_network(folder)
}

/// Where one folder of `folders` belongs in the reply's two lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presence {
    Missing,
    Unreachable,
    Neither,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    MacOs,
    Linux,
    Windows,
}

const HOST_PLATFORM: Platform = if cfg!(target_os = "macos") {
    Platform::MacOs
} else if cfg!(target_os = "windows") {
    Platform::Windows
} else {
    Platform::Linux
};

fn real_stat(path: &Path) -> std::io::Result<bool> {
    std::fs::metadata(path).map(|meta| meta.is_dir())
}

fn folder_presence(folder: &Path) -> Presence {
    if !usable(folder) {
        return Presence::Neither;
    }
    folder_presence_on(folder, HOST_PLATFORM, &real_stat)
}

fn folder_presence_on(
    folder: &Path,
    platform: Platform,
    stat: &dyn Fn(&Path) -> std::io::Result<bool>,
) -> Presence {
    // `usable` is checked by the caller (`folder_presence`); keeping the
    // platform as an argument lets tests exercise each OS's drive rules.
    match stat(folder) {
        Ok(true) => return Presence::Neither,
        // A plain file where a folder once was: the drive is here, the folder isn't.
        Ok(false) => return Presence::Missing,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(_) => return Presence::Neither,
    }
    // Below `/mnt` an empty mount-point directory often stays after a drive
    // unmounts, so a missing path there never proves anything about the drive.
    if platform == Platform::Linux && below_mnt(folder) {
        return Presence::Neither;
    }
    let Some(root) = drive_root(platform, folder) else {
        return Presence::Missing;
    };
    if root == folder {
        // The folder is its own mount root and we just saw it isn't there.
        return Presence::Unreachable;
    }
    match stat(&root) {
        Ok(_) => Presence::Missing,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Presence::Unreachable
        }
        Err(_) => Presence::Neither,
    }
}

fn below_mnt(folder: &Path) -> bool {
    use std::path::Component;
    let mut parts = folder.components();
    matches!(parts.next(), Some(Component::RootDir))
        && matches!(parts.next(), Some(Component::Normal(name)) if name == "mnt")
        && parts.next().is_some()
}

/// The removable-drive mount root `folder` lies in or under, by the rules of
/// `platform`. Windows prefixes are read from the string so tests on other
/// systems can pass `C:\...` paths.
fn drive_root(platform: Platform, folder: &Path) -> Option<PathBuf> {
    use std::path::Component::{Normal, RootDir};
    let mut parts = folder.components();
    match platform {
        Platform::MacOs => {
            if !matches!(parts.next(), Some(RootDir))
                || !matches!(parts.next(), Some(Normal(v)) if v == "Volumes")
            {
                return None;
            }
            match parts.next() {
                Some(Normal(name)) => Some(Path::new("/Volumes").join(name)),
                _ => None,
            }
        }
        Platform::Linux => {
            if !matches!(parts.next(), Some(RootDir)) {
                return None;
            }
            match parts.next() {
                Some(Normal(top)) if top == "media" => {
                    let user = parts.next();
                    let name = parts.next();
                    match (user, name) {
                        (Some(Normal(user)), Some(Normal(name))) => {
                            Some(Path::new("/media").join(user).join(name))
                        }
                        _ => None,
                    }
                }
                Some(Normal(top)) if top == "run" => {
                    if !matches!(parts.next(), Some(Normal(media)) if media == "media") {
                        return None;
                    }
                    match (parts.next(), parts.next()) {
                        (Some(Normal(user)), Some(Normal(name))) => {
                            Some(Path::new("/run/media").join(user).join(name))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        Platform::Windows => {
            let text = folder.as_os_str().to_string_lossy();
            let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
            let bytes = text.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
            {
                Some(PathBuf::from(&text[..3]))
            } else {
                None
            }
        }
    }
}

/// Fill `missing_folders` and `unreachable_folders` for the rows already cut
/// to what the reply returns. Each distinct folder is looked at once.
fn fill_folder_states(reply: &mut ProjectsReply, presence: &dyn Fn(&Path) -> Presence) {
    let mut looked = HashMap::new();
    for project in &mut reply.projects {
        let (missing, unreachable) = fill_lists(&project.folders, &mut looked, presence);
        project.missing_folders = missing;
        project.unreachable_folders = unreachable;
    }
    for project in &mut reply.projects_without_folder {
        let (missing, unreachable) = fill_lists(&project.folders, &mut looked, presence);
        project.missing_folders = missing;
        project.unreachable_folders = unreachable;
    }
}

fn fill_lists(
    folders: &[String],
    looked: &mut HashMap<String, Presence>,
    presence: &dyn Fn(&Path) -> Presence,
) -> (Vec<String>, Vec<String>) {
    let mut missing = Vec::new();
    let mut unreachable = Vec::new();
    for name in folders {
        let state = match looked.get(name.as_str()) {
            Some(state) => *state,
            None => {
                let state = presence(Path::new(name));
                looked.insert(name.clone(), state);
                state
            }
        };
        match state {
            Presence::Missing => missing.push(name.clone()),
            Presence::Unreachable => unreachable.push(name.clone()),
            Presence::Neither => {}
        }
    }
    (missing, unreachable)
}

/// `folder` as a chat spells it, if one of them ran there. Git records real
/// paths, so a worktree can name its main checkout differently than the chats
/// do, and the app matches folders by their text.
fn spelled_as_in_chats(folder: PathBuf, chats: &[String]) -> Option<String> {
    if let Some(named) = chats
        .iter()
        .find(|name| key::node_path_resolve(Path::new(name)) == folder)
    {
        return Some(named.clone());
    }
    let real = folder.canonicalize().ok()?;
    chats
        .iter()
        .find(|name| {
            let named = Path::new(name);
            usable(named) && named.canonicalize().is_ok_and(|named| named == real)
        })
        .cloned()
        .or_else(|| folder.to_str().map(str::to_owned))
}

#[cfg(test)]
#[path = "projects_tests.rs"]
mod tests;
