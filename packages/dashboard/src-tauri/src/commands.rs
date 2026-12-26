use crate::embedding_probe::{
    expand_config_value, probe_embedding_endpoint, EmbeddingProbeOptions, EmbeddingProbeOutcome,
    TokenExpandError,
};
use crate::process_ext::NoWindowExtTokio;
use crate::{config, db, log_parser, AppState};
use std::collections::BTreeMap;
#[cfg(unix)]
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::State;
use tokio::io::AsyncReadExt;
use tokio::time::Instant;

// ── Memory commands ─────────────────────────────────────────

// `(async)` runs this synchronous body on a worker thread instead of the
// webview main thread. get_projects is heavy (a GROUP BY over the full
// opencode.db plus a recursive Pi session-dir scan), so on the main thread it
// froze the UI for ~1-2s on every History re-entry. There are no await points,
// so the borrowed `State` lifetime is fine.
#[tauri::command(async)]
pub fn get_projects(state: State<'_, AppState>) -> Result<Vec<db::ProjectInfo>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_projects(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
pub fn get_memories(
    state: State<'_, AppState>,
    project: Option<String>,
    workspace_id: Option<i64>,
    status: Option<String>,
    category: Option<String>,
    search: Option<String>,
    exclude_archived: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Vec<db::Memory>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_memories_filtered(
        &conn,
        project.as_deref(),
        workspace_id,
        status.as_deref(),
        category.as_deref(),
        search.as_deref(),
        exclude_archived.unwrap_or(false),
        limit.unwrap_or(100),
        offset.unwrap_or(0),
    )
    .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_memory_stats(
    state: State<'_, AppState>,
    project: Option<String>,
    workspace_id: Option<i64>,
    status: Option<String>,
    search: Option<String>,
    include_archived: Option<bool>,
) -> Result<db::MemoryStats, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_memory_stats_scoped(
        &conn,
        db::MemoryStatsScope {
            project: project.as_deref(),
            workspace_id,
            status: status.as_deref().filter(|value| !value.is_empty()),
            search: search.as_deref().filter(|value| !value.trim().is_empty()),
            include_archived: include_archived.unwrap_or(false),
        },
    )
    .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_primers(
    state: State<'_, AppState>,
    project: Option<String>,
) -> Result<Vec<db::Primer>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_primers(&conn, project.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_primer_candidates(
    state: State<'_, AppState>,
    project: Option<String>,
) -> Result<Vec<db::PrimerCandidate>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_primer_candidates(&conn, project.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_mural(
    state: State<'_, AppState>,
    project: Option<String>,
) -> Result<Option<db::MuralManifest>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_mural(&conn, project.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn workspace_schema_ready(state: State<'_, AppState>) -> Result<bool, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    crate::workspaces::workspace_schema_ready(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_workspaces(
    state: State<'_, AppState>,
) -> Result<Vec<crate::workspaces::WorkspaceListItem>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    crate::workspaces::list_workspaces(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_workspace_summaries(
    state: State<'_, AppState>,
) -> Result<Vec<crate::workspaces::WorkspaceSummary>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    crate::workspaces::list_workspace_summaries(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn create_workspace(state: State<'_, AppState>, name: String) -> Result<i64, String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    crate::workspaces::create_workspace(&mut conn, &name).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn rename_workspace(
    state: State<'_, AppState>,
    workspace_id: i64,
    name: String,
) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    crate::workspaces::rename_workspace(&mut conn, workspace_id, &name).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn delete_workspace(state: State<'_, AppState>, workspace_id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    crate::workspaces::delete_workspace(&mut conn, workspace_id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn apply_workspace_changes(
    state: State<'_, AppState>,
    workspace_id: i64,
    rename: Option<String>,
    add_members: Vec<crate::workspaces::WorkspaceMemberChange>,
    remove_members: Vec<String>,
    set_display_names: Vec<crate::workspaces::WorkspaceDisplayNameChange>,
    share_categories: Option<Vec<String>>,
) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    crate::workspaces::apply_workspace_changes(
        &mut conn,
        workspace_id,
        rename,
        add_members,
        remove_members,
        set_display_names,
        share_categories,
    )
    .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn update_memory_status(
    state: State<'_, AppState>,
    memory_id: i64,
    status: String,
) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::update_memory_status(&mut conn, memory_id, &status).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn update_memory_content(
    state: State<'_, AppState>,
    memory_id: i64,
    content: String,
) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::update_memory_content(&mut conn, memory_id, &content).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn update_memory_category(
    state: State<'_, AppState>,
    memory_id: i64,
    category: String,
) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::update_memory_category(&mut conn, memory_id, &category).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn delete_memory(state: State<'_, AppState>, memory_id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::delete_memory(&mut conn, memory_id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn bulk_update_memory_status(
    state: State<'_, AppState>,
    memory_ids: Vec<i64>,
    status: String,
) -> Result<usize, String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::bulk_update_memory_status(&mut conn, &memory_ids, &status).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn bulk_delete_memory(
    state: State<'_, AppState>,
    memory_ids: Vec<i64>,
) -> Result<usize, String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::bulk_delete_memory(&mut conn, &memory_ids).map_err(|e| e.to_string())
}

// ── Session commands ────────────────────────────────────────

#[tauri::command(async)]
pub fn get_sessions(state: State<'_, AppState>) -> Result<Vec<db::SessionSummary>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_sessions(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_sessions(filter: Option<db::SessionFilter>) -> Vec<db::SessionRow> {
    db::list_all_sessions(filter.unwrap_or_default())
}

#[tauri::command(async)]
pub fn list_sessions_paged(filter: Option<db::SessionFilter>) -> db::PagedSessions {
    db::list_sessions_paged(filter.unwrap_or_default())
}

#[tauri::command(async)]
pub fn get_session_detail(
    state: State<'_, AppState>,
    harness: String,
    session_id: String,
) -> Result<db::SessionDetail, String> {
    let harness = harness.parse::<db::Harness>()?;
    let conn = state
        .get_db_path()
        .ok()
        .and_then(|path| db::open_readonly(&path).ok());
    db::get_session_detail(conn.as_ref(), harness, &session_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("session not found: {session_id}"))
}

#[tauri::command(async)]
pub fn get_session_cache_events(
    harness: String,
    session_id: String,
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<db::DbCacheEvent> {
    match harness.parse::<db::Harness>() {
        Ok(harness) => db::get_session_cache_events(harness, &session_id, limit, since_timestamp),
        Err(_) => Vec::new(),
    }
}

#[tauri::command(async)]
pub fn get_session_cache_events_by_turns(
    harness: String,
    session_id: String,
    target_turns: usize,
) -> Vec<db::DbCacheEvent> {
    match harness.parse::<db::Harness>() {
        Ok(harness) => {
            db::get_session_cache_events_by_turn_count(harness, &session_id, target_turns)
        }
        Err(_) => Vec::new(),
    }
}

/// Lazy fetch for the Messages tab; see `db::get_session_messages` for why
/// this is split from `get_session_detail`.
#[tauri::command(async)]
pub fn get_session_messages(
    harness: String,
    session_id: String,
) -> Result<Vec<db::SessionMessageRow>, String> {
    let harness = harness.parse::<db::Harness>()?;
    db::get_session_messages(harness, &session_id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_subagent_invocations(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<db::SubagentInvocation>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_subagent_invocations(&conn, &session_id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_subagent_totals_by_subagent(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<db::SubagentTotals>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_subagent_totals_by_subagent(&conn, &session_id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn enumerate_projects() -> Vec<db::ProjectRow> {
    db::enumerate_projects()
}

#[tauri::command(async)]
pub fn enumerate_memory_projects(
    state: State<'_, AppState>,
) -> Result<Vec<db::ProjectRow>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::enumerate_memory_projects(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_project_cards(state: State<'_, AppState>) -> Result<Vec<db::ProjectCard>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    Ok(db::get_project_cards(&conn))
}

#[tauri::command(async)]
pub fn get_compartments(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<db::Compartment>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_compartments(&conn, &session_id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_session_facts(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<db::SessionFact>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_session_facts(&conn, &session_id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_session_notes(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<db::Note>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_session_notes(&conn, &session_id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_smart_notes(
    state: State<'_, AppState>,
    project_path: String,
) -> Result<Vec<db::Note>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_smart_notes(&conn, &project_path).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn update_session_fact(
    state: State<'_, AppState>,
    fact_id: i64,
    content: String,
) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::update_session_fact(&mut conn, fact_id, &content).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command(async)]
pub fn delete_session_fact(state: State<'_, AppState>, fact_id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::delete_session_fact(&mut conn, fact_id).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command(async)]
pub fn update_note(
    state: State<'_, AppState>,
    note_id: i64,
    content: String,
) -> Result<(), String> {
    let path = state.get_db_path()?;
    let conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::update_note(&conn, note_id, &content).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command(async)]
pub fn delete_note(state: State<'_, AppState>, note_id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::delete_note(&conn, note_id).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command(async)]
pub fn dismiss_note(state: State<'_, AppState>, note_id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::dismiss_note(&conn, note_id).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command(async)]
pub fn get_session_meta(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Option<db::SessionMetaRow>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_session_meta(&conn, &session_id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_context_token_breakdown(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Option<db::ContextTokenBreakdown>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_context_token_breakdown(&conn, &session_id).map_err(|e| e.to_string())
}

// ── Dreamer commands ────────────────────────────────────────

#[tauri::command(async)]
pub fn get_task_schedule_state(
    state: State<'_, AppState>,
) -> Result<Vec<db::TaskScheduleEntry>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_task_schedule_state(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_dream_state(state: State<'_, AppState>) -> Result<Vec<db::DreamStateEntry>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_dream_state(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_dreamer_projects(state: State<'_, AppState>) -> Result<Vec<db::DreamerProject>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_dreamer_projects(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_dream_runs(
    state: State<'_, AppState>,
    project_path: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<db::DreamRun>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_dream_runs(&conn, project_path.as_deref(), limit.unwrap_or(20))
}

#[tauri::command(async)]
pub fn get_dream_run_memory_changes(
    state: State<'_, AppState>,
    run_id: i64,
) -> Result<db::DreamRunMemoryDetail, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_dream_run_memory_changes(&conn, run_id)
}

// ── Log commands ────────────────────────────────────────────

#[tauri::command(async)]
pub fn get_log_paths() -> Vec<String> {
    log_parser::resolve_log_paths()
        .into_iter()
        .map(|path| path.to_string_lossy().to_string())
        .collect()
}

#[tauri::command(async)]
pub fn get_log_entries(max_lines: Option<usize>) -> Vec<log_parser::LogEntry> {
    let log_paths = log_parser::resolve_log_paths();
    log_parser::read_log_tails(&log_paths, max_lines.unwrap_or(500))
}

#[tauri::command(async)]
pub fn get_cache_events(max_lines: Option<usize>) -> Vec<log_parser::CacheEvent> {
    let log_paths = log_parser::resolve_log_paths();
    let entries = log_parser::read_log_tails(&log_paths, max_lines.unwrap_or(2000));
    log_parser::extract_cache_events(&entries)
}

#[tauri::command(async)]
pub fn get_session_cache_stats(
    max_lines: Option<usize>,
    limit: Option<usize>,
) -> Vec<log_parser::SessionCacheStats> {
    let log_paths = log_parser::resolve_log_paths();
    let entries = log_parser::read_log_tails(&log_paths, max_lines.unwrap_or(5000));
    let events = log_parser::extract_cache_events(&entries);
    log_parser::aggregate_session_cache_stats(&events, limit.unwrap_or(5))
}

#[tauri::command(async)]
pub fn get_cache_events_from_db(
    limit: Option<usize>,
    since_timestamp: Option<i64>,
) -> Vec<db::DbCacheEvent> {
    db::get_cache_events_from_db(limit.unwrap_or(200), since_timestamp)
}

#[tauri::command(async)]
pub fn get_session_cache_stats_from_db(
    limit: Option<usize>,
    show_unmanaged: Option<bool>,
    hide_subagents: Option<bool>,
    harness_filter: Option<db::Harness>,
) -> Vec<db::SessionCacheStats> {
    db::get_session_cache_stats_from_db(
        limit.unwrap_or(5),
        show_unmanaged.unwrap_or(false),
        hide_subagents.unwrap_or(false),
        harness_filter,
    )
}

// ── Config commands ─────────────────────────────────────────

#[tauri::command(async)]
pub fn get_config(source: String, project_path: Option<String>) -> config::ConfigFile {
    match source.as_str() {
        "project" => {
            let proj = project_path.unwrap_or_else(|| ".".to_string());
            let path = config::resolve_project_config_path(&proj);
            config::read_config(&path, "project")
        }
        _ => {
            let path = config::resolve_user_config_path(&config::config_home());
            config::read_config(&path, "user")
        }
    }
}

#[tauri::command(async)]
pub fn save_config(source: String, content: String) -> Result<(), String> {
    let path = match source.as_str() {
        "user" => config::resolve_user_config_path(&config::config_home()),
        _ => return Err("Only user config editing is supported in V1".to_string()),
    };
    config::write_config(&path, &content)
}

#[tauri::command(async)]
pub fn get_project_configs(state: State<'_, AppState>) -> Vec<config::ProjectConfigEntry> {
    let db_path = state.get_db_path().ok();
    config::discover_project_configs_with_db(
        db_path.as_ref(),
        &db::data_home(),
        &config::config_home(),
        &db::opencode_overrides(),
    )
}

#[tauri::command(async)]
pub fn save_project_config(project_path: String, content: String) -> Result<(), String> {
    config::write_project_config(&project_path, &content)
}

// ── Model commands ──────────────────────────────────────────

const OPENCODE_DESKTOP_APP_IDS: [&str; 3] = [
    "ai.opencode.desktop",
    "ai.opencode.desktop.beta",
    "ai.opencode.desktop.dev",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DesktopPlatform {
    Macos,
    Windows,
    Linux,
}

#[derive(Clone, Debug)]
struct OpencodeDesktopEnv {
    home: Option<PathBuf>,
    appdata: Option<PathBuf>,
    localappdata: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    xdg_data_home: Option<PathBuf>,
    mac_system_applications: PathBuf,
}

impl OpencodeDesktopEnv {
    fn from_process() -> Self {
        let home = env_path("HOME")
            .or_else(|| env_path("USERPROFILE"))
            .or_else(dirs::home_dir);
        Self::resolve(
            home,
            env_path("APPDATA"),
            env_path("LOCALAPPDATA"),
            env_path("XDG_CONFIG_HOME"),
            env_path("XDG_DATA_HOME"),
        )
    }

    /// Derive the env from already-resolved roots. Falls back to home-derived
    /// Windows AppData roots when those env vars are unset, so a Desktop user is
    /// never misreported as having no OpenCode install just because %APPDATA% /
    /// %LOCALAPPDATA% are absent in this process environment. Kept in lockstep
    /// with the CLI's opencode-detect.ts fallbacks.
    fn resolve(
        home: Option<PathBuf>,
        appdata: Option<PathBuf>,
        localappdata: Option<PathBuf>,
        xdg_config_home: Option<PathBuf>,
        xdg_data_home: Option<PathBuf>,
    ) -> Self {
        let appdata = appdata.or_else(|| home.as_ref().map(|h| h.join("AppData").join("Roaming")));
        let localappdata =
            localappdata.or_else(|| home.as_ref().map(|h| h.join("AppData").join("Local")));
        Self {
            home,
            appdata,
            localappdata,
            xdg_config_home,
            xdg_data_home,
            mac_system_applications: PathBuf::from("/Applications"),
        }
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).and_then(|value| {
        if value.is_empty() {
            None
        } else {
            Some(PathBuf::from(value))
        }
    })
}

fn current_desktop_platform() -> DesktopPlatform {
    if cfg!(target_os = "macos") {
        DesktopPlatform::Macos
    } else if cfg!(target_os = "windows") {
        DesktopPlatform::Windows
    } else {
        DesktopPlatform::Linux
    }
}

fn opencode_cli_candidates() -> Vec<String> {
    // GUI apps do not inherit every shell PATH, so keep this list in one place
    // for model discovery and install-state detection.
    if cfg!(target_os = "windows") {
        windows_opencode_candidates(
            std::env::var("USERPROFILE").ok().as_deref(),
            std::env::var("APPDATA").ok().as_deref(),
            std::env::var("LOCALAPPDATA").ok().as_deref(),
        )
    } else {
        let home = std::env::var("HOME").unwrap_or_default();
        vec![
            format!("{}/.opencode/bin/opencode", home),
            "opencode".to_string(),
            format!("{}/.local/bin/opencode", home),
            "/usr/local/bin/opencode".to_string(),
            "/opt/homebrew/bin/opencode".to_string(),
            format!("{}/.local/share/mise/shims/opencode", home),
            format!("{}/.asdf/shims/opencode", home),
            format!("{}/.volta/bin/opencode", home),
        ]
    }
}

/// Windows OpenCode CLI candidates, as absolute paths tried directly (so they
/// work even though a GUI launch does not inherit the user's shell PATH). Pure
/// over its env inputs so it can be unit-tested without touching process env.
///
/// pnpm is the key #149 addition: pnpm installs global bins under
/// `%LOCALAPPDATA%\pnpm\<name>.cmd` (its store) AND links them into
/// `%LOCALAPPDATA%\pnpm\bin\<name>.cmd` (the dir it puts on PATH). Neither is on
/// a GUI process's PATH, so `where.exe` misses them; listing the absolute paths
/// here finds them. A direct `.cmd` launch works on Windows (verified), so no
/// `cmd /C` wrapper is needed.
fn windows_opencode_candidates(
    userprofile: Option<&str>,
    appdata: Option<&str>,
    localappdata: Option<&str>,
) -> Vec<String> {
    let mut list = Vec::new();
    if let Some(p) = userprofile.filter(|s| !s.is_empty()) {
        list.push(format!("{p}\\.opencode\\bin\\opencode.exe"));
    }
    if let Some(p) = appdata.filter(|s| !s.is_empty()) {
        list.push(format!("{p}\\npm\\opencode.cmd"));
        list.push(format!("{p}\\npm\\opencode.exe"));
    }
    if let Some(p) = localappdata.filter(|s| !s.is_empty()) {
        // pnpm: both the bin-link dir (on PATH for shells) and the store root.
        list.push(format!("{p}\\pnpm\\bin\\opencode.cmd"));
        list.push(format!("{p}\\pnpm\\opencode.cmd"));
        list.push(format!("{p}\\Microsoft\\WinGet\\Links\\opencode.exe"));
    }
    if let Some(p) = userprofile.filter(|s| !s.is_empty()) {
        list.push(format!("{p}\\scoop\\shims\\opencode.exe"));
    }
    if let Some(p) = localappdata.filter(|s| !s.is_empty()) {
        list.push(format!("{p}\\opencode\\bin\\opencode.exe"));
    }
    list.push("opencode".to_string());
    list.push("opencode.exe".to_string());
    list
}

fn opencode_desktop_settings_paths(
    platform: DesktopPlatform,
    env: &OpencodeDesktopEnv,
) -> Vec<PathBuf> {
    let Some(user_data_dir) = (match platform {
        DesktopPlatform::Macos => env
            .home
            .as_ref()
            .map(|home| home.join("Library").join("Application Support")),
        DesktopPlatform::Windows => env.appdata.clone(),
        DesktopPlatform::Linux => env
            .xdg_config_home
            .clone()
            .or_else(|| env.home.as_ref().map(|home| home.join(".config"))),
    }) else {
        return Vec::new();
    };

    OPENCODE_DESKTOP_APP_IDS
        .iter()
        .map(|app_id| user_data_dir.join(app_id).join("opencode.settings"))
        .collect()
}

fn opencode_desktop_app_paths(platform: DesktopPlatform, env: &OpencodeDesktopEnv) -> Vec<PathBuf> {
    match platform {
        DesktopPlatform::Macos => {
            let mut paths = vec![env.mac_system_applications.join("OpenCode.app")];
            if let Some(home) = &env.home {
                paths.push(home.join("Applications").join("OpenCode.app"));
            }
            paths
        }
        DesktopPlatform::Windows => env
            .localappdata
            .as_ref()
            .map(|localappdata| {
                vec![localappdata
                    .join("Programs")
                    .join("OpenCode")
                    .join("OpenCode.exe")]
            })
            .unwrap_or_default(),
        DesktopPlatform::Linux => {
            let Some(data_dir) = env.xdg_data_home.clone().or_else(|| {
                env.home
                    .as_ref()
                    .map(|home| home.join(".local").join("share"))
            }) else {
                return Vec::new();
            };
            OPENCODE_DESKTOP_APP_IDS
                .iter()
                .map(|app_id| {
                    data_dir
                        .join("applications")
                        .join(format!("{app_id}.desktop"))
                })
                .collect()
        }
    }
}

fn opencode_desktop_detected_for_env(platform: DesktopPlatform, env: &OpencodeDesktopEnv) -> bool {
    // OpenCode Desktop runs its server as an Electron sidecar, so a Desktop-only
    // install has no CLI for model discovery. These canonical markers are shared
    // with packages/cli/src/lib/opencode-detect.ts and must stay in lockstep.
    opencode_desktop_settings_paths(platform, env)
        .iter()
        .any(|path| path.is_file())
        || opencode_desktop_app_paths(platform, env)
            .iter()
            .any(|path| path.exists())
}

fn opencode_desktop_detected() -> bool {
    opencode_desktop_detected_for_env(
        current_desktop_platform(),
        &OpencodeDesktopEnv::from_process(),
    )
}

/// Timeout for one short CLI probe, not for discovery across all candidates.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Run a binary with args, bounded by [`PROBE_TIMEOUT`]. `kill_on_drop` reaps
/// the child when the future is dropped on timeout so orphans do not accumulate.
async fn run_bounded_binary(
    program: &str,
    args: &[&str],
    env: &ProbeEnvironment,
) -> Option<String> {
    let mut command = tokio::process::Command::new(program);
    command.args(args).no_window().kill_on_drop(true);
    env.apply(&mut command);
    run_bounded_command(command, PROBE_TIMEOUT)
        .await
        .map(|stdout| String::from_utf8_lossy(&stdout).into_owned())
}

async fn run_bounded_command(
    mut command: tokio::process::Command,
    timeout: std::time::Duration,
) -> Option<Vec<u8>> {
    match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) if output.status.success() => Some(output.stdout),
        _ => None,
    }
}

const NO_LOGIN_SHELL_ENVIRONMENT: &str =
    "Couldn't list OpenCode models because the dashboard couldn't read your login shell environment.";

#[derive(Clone)]
enum ProbeEnvironment {
    #[cfg(unix)]
    LoginShell(Arc<LoginShellEnvironment>),
    DashboardProcess,
}

impl ProbeEnvironment {
    fn apply(&self, _command: &mut tokio::process::Command) {
        match self {
            #[cfg(unix)]
            Self::LoginShell(env) => {
                _command.env_clear().envs(&env.vars);
            }
            Self::DashboardProcess => {
                #[cfg(unix)]
                _command.env_clear().envs(dashboard_probe_vars());
            }
        }
    }

    async fn run_shell_fallback(&self, _command: &str, _cwd: Option<&Path>) -> Option<Vec<u8>> {
        match self {
            // PATH in the captured environment finds binaries directly. Only
            // shell functions and aliases need another login shell to resolve.
            #[cfg(unix)]
            Self::LoginShell(env) => {
                let mut command = login_shell_command(&env.shell, _command, _cwd);
                self.apply(&mut command);
                run_bounded_command(command, PROBE_TIMEOUT).await
            }
            Self::DashboardProcess => None,
        }
    }
}

async fn model_probe_environment(_cwd: Option<&Path>) -> Result<ProbeEnvironment, ()> {
    #[cfg(unix)]
    {
        static ENV: tokio::sync::OnceCell<ProbeEnvironment> = tokio::sync::OnceCell::const_new();
        read_login_shell_environment(
            &ENV,
            std::env::var_os("SHELL").as_deref(),
            _cwd,
            [Duration::from_secs(3), PROBE_TIMEOUT],
        )
        .await
    }
    #[cfg(not(unix))]
    {
        Ok(ProbeEnvironment::DashboardProcess)
    }
}

#[cfg(unix)]
struct LoginShellEnvironment {
    shell: OsString,
    vars: BTreeMap<OsString, OsString>,
}

// Some shells print greetings or diagnostics on stdout before (or after) the
// command. NUL-delimited markers can't be confused with environment records.
// Let printf interpret the escapes and use semicolons even in shells without &&.
// printf has no folder because some systems, such as NixOS, have none in
// /usr/bin; most shells have it built in, and tcsh finds it in PATH.
#[cfg(unix)]
const SHELL_ENV_COMMAND: &str =
    r"printf '\000MC_ENV_BEGIN\000'; /usr/bin/env -0; printf 'MC_ENV_END\000'";

#[cfg(unix)]
async fn read_login_shell_environment(
    cache: &tokio::sync::OnceCell<ProbeEnvironment>,
    shell: Option<&OsStr>,
    cwd: Option<&Path>,
    timeouts: [Duration; 2],
) -> Result<ProbeEnvironment, ()> {
    // Keep only successful snapshots. Try once more with a longer deadline
    // because shell startup after a reboot can take longer than usual.
    cache
        .get_or_try_init(|| async {
            // Without a login shell, as in many containers, the dashboard's
            // own environment is the only one there is.
            let Some(shell) = shell.filter(|shell| !shell.is_empty()) else {
                return Ok(ProbeEnvironment::DashboardProcess);
            };
            let vars = dashboard_probe_vars();
            for timeout in timeouts {
                let mut command = login_shell_command(shell, SHELL_ENV_COMMAND, cwd);
                command.env_clear().envs(&vars);
                if let Some(vars) = run_bounded_command(command, timeout)
                    .await
                    .and_then(|stdout| parse_login_shell_environment(&stdout))
                {
                    return Ok(ProbeEnvironment::LoginShell(Arc::new(
                        LoginShellEnvironment {
                            shell: shell.to_owned(),
                            vars,
                        },
                    )));
                }
            }
            Err(())
        })
        .await
        .cloned()
}

#[cfg(unix)]
fn parse_login_shell_environment(stdout: &[u8]) -> Option<BTreeMap<OsString, OsString>> {
    use std::os::unix::ffi::OsStrExt;

    let mut records = stdout.split_inclusive(|&byte| byte == 0);
    records.find(|&record| record == b"MC_ENV_BEGIN\0")?;
    let mut vars = BTreeMap::new();
    for record in records {
        let record = record.strip_suffix(b"\0")?;
        if record == b"MC_ENV_END" {
            return (!vars.is_empty()).then_some(vars);
        }
        let equal = record.iter().position(|&byte| byte == b'=')?;
        if equal == 0 {
            return None;
        }
        vars.insert(
            OsStr::from_bytes(&record[..equal]).to_owned(),
            OsStr::from_bytes(&record[equal + 1..]).to_owned(),
        );
    }
    None
}

#[cfg(unix)]
fn dashboard_probe_vars() -> BTreeMap<OsString, OsString> {
    let mut vars = std::env::vars_os().collect();
    remove_dashboard_markers(&mut vars);
    vars
}

#[cfg(unix)]
fn remove_dashboard_markers(vars: &mut BTreeMap<OsString, OsString>) {
    // Strip launcher state before startup files run, so explicit shell exports
    // of the same names still make it into the snapshot.
    for key in ["XPC_SERVICE_NAME", "XPC_FLAGS"] {
        vars.remove(OsStr::new(key));
    }
    let appdir = vars.remove(OsStr::new("APPDIR"));
    let appimage = vars.remove(OsStr::new("APPIMAGE"));
    if appdir.is_none() && appimage.is_none() {
        return;
    }
    for key in [
        "ARGV0",
        "OWD",
        "APPIMAGE_EXTRACT_AND_RUN",
        "APPIMAGE_GTK_THEME",
        "GTK_THEME",
        "GDK_BACKEND",
        "GST_REGISTRY_REUSE_PLUGIN_SCANNER",
    ] {
        vars.remove(OsStr::new(key));
    }
    let Some(appdir) = appdir
        .as_deref()
        .map(Path::new)
        .filter(|path| path.is_absolute())
    else {
        return;
    };
    for key in [
        "PATH",
        "LD_LIBRARY_PATH",
        "XDG_DATA_DIRS",
        "GTK_DATA_PREFIX",
        "GSETTINGS_SCHEMA_DIR",
        "GIO_MODULE_DIR",
        "GDK_PIXBUF_MODULE_FILE",
        "GST_PLUGIN_SYSTEM_PATH_1_0",
        "GST_PLUGIN_PATH_1_0",
        "GST_PLUGIN_SCANNER_1_0",
        "GST_PTP_HELPER_1_0",
    ]
    .map(OsStr::new)
    {
        let Some(value) = vars.get(key) else { continue };
        let paths: Vec<_> = std::env::split_paths(value).collect();
        let outside: Vec<_> = paths
            .iter()
            .filter(|path| !path.starts_with(appdir))
            .collect();
        if outside.len() != paths.len() {
            if outside.is_empty() {
                vars.remove(key);
            } else if let Ok(value) = std::env::join_paths(outside) {
                vars.insert(key.to_owned(), value);
            }
        }
    }
}

#[cfg(unix)]
fn login_shell_command(
    shell: impl AsRef<OsStr>,
    command: &str,
    cwd: Option<&Path>,
) -> tokio::process::Command {
    let shell = shell.as_ref();
    let mut shell_command = tokio::process::Command::new(shell);
    // csh and tcsh only accept -l by itself. A leading dash in argv[0]
    // selects login mode without taking away the -c option.
    match Path::new(shell).file_name().and_then(OsStr::to_str) {
        Some("csh" | "tcsh") => shell_command.arg0("-tcsh"),
        _ => shell_command.arg("-l"),
    };
    shell_command.arg("-c").arg(command);
    if let Some(cwd) = cwd {
        shell_command.current_dir(cwd);
    }
    shell_command.no_window().kill_on_drop(true);
    shell_command
}

#[cfg(unix)]
const LEGACY_LOGIN_SHELL_MODEL_COMMAND: &str = "opencode models";

/// Build an OpenCode CLI probe that runs in `cwd`. OpenCode opens a project
/// location in its working directory, so a probe that inherits the dashboard's
/// directory (for an AppImage, its temporary mount) adds a false project (#964).
fn opencode_probe_command(
    bin: &str,
    args: &[&str],
    cwd: &Path,
    env: &ProbeEnvironment,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(bin);
    command
        .args(args)
        .current_dir(cwd)
        .no_window()
        .kill_on_drop(true);
    env.apply(&mut command);
    command
}

const NO_OPENCODE_PROBE_DIR: &str = "no safe working folder. Set MAGIC_CONTEXT_STORAGE_DIR to a folder outside the system temp folder and the AppImage mount, then restart the dashboard.";

fn opencode_probe_dir() -> Option<PathBuf> {
    let appdir = std::env::var_os("APPDIR").map(PathBuf::from);
    opencode_probe_dir_from(
        log_parser::resolve_storage_dir(),
        dirs::home_dir(),
        &std::env::temp_dir(),
        appdir.as_deref(),
    )
}

fn opencode_probe_dir_from(
    storage: Option<PathBuf>,
    home: Option<PathBuf>,
    temp: &Path,
    appdir: Option<&Path>,
) -> Option<PathBuf> {
    let safe_dir = |dir: &Path| {
        if !dir.is_absolute() {
            return None;
        }
        let dir = dir.canonicalize().ok()?;
        // A filesystem root (`/`, or a drive root on Windows) would let OpenCode open the
        // whole filesystem as a project, for example with `HOME=/` in a container.
        (dir.is_dir()
            && dir.parent().is_some()
            && opencode_probe_dir_outside(&dir, temp)
            && appdir.is_none_or(|root| opencode_probe_dir_outside(&dir, root)))
        .then_some(dir)
    };

    if let Some(dir) = storage.filter(|dir| dir.is_absolute()) {
        match config::ensure_private_config_directory(&dir) {
            Ok(()) => {
                if let Some(dir) = safe_dir(&dir) {
                    return Some(dir);
                }
            }
            Err(err) => eprintln!(
                "WARN: cannot prepare {} for the OpenCode probe ({err})",
                dir.display()
            ),
        }
    }
    home.as_deref().and_then(safe_dir)
}

fn opencode_probe_dir_outside(dir: &Path, root: &Path) -> bool {
    match root.canonicalize() {
        Ok(root) => !dir.starts_with(root),
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(any(windows, test))]
fn pick_first_line(stdout: &str) -> Option<String> {
    let first_line = stdout.lines().next()?.trim().to_string();
    if !first_line.is_empty() {
        Some(first_line)
    } else {
        None
    }
}

#[cfg(windows)]
async fn resolve_via_where(tool: &str) -> Option<String> {
    let fut = tokio::process::Command::new("where.exe")
        .arg(tool)
        .no_window()
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(PROBE_TIMEOUT, fut).await {
        Ok(Ok(output)) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            pick_first_line(&stdout)
        }
        _ => None,
    }
}

#[cfg(not(windows))]
async fn resolve_via_where(_tool: &str) -> Option<String> {
    None
}

async fn opencode_cli_available() -> bool {
    let Some(cwd) = opencode_probe_dir() else {
        eprintln!("WARN: cannot check the OpenCode version: {NO_OPENCODE_PROBE_DIR}");
        return false;
    };
    // Asking for the version starts no service, so the dashboard's own
    // environment will do when the login shell's can't be read.
    let env = model_probe_environment(Some(&cwd))
        .await
        .unwrap_or(ProbeEnvironment::DashboardProcess);
    for bin in opencode_cli_candidates() {
        if run_bounded_command(
            opencode_probe_command(&bin, &["--version"], &cwd, &env),
            PROBE_TIMEOUT,
        )
        .await
        .is_some()
        {
            return true;
        }
    }

    if cfg!(target_os = "windows") {
        if let Some(bin) = resolve_via_where("opencode").await {
            if run_bounded_command(
                opencode_probe_command(&bin, &["--version"], &cwd, &env),
                PROBE_TIMEOUT,
            )
            .await
            .is_some()
            {
                return true;
            }
        }
    }

    env.run_shell_fallback("opencode --version", Some(&cwd))
        .await
        .is_some()
}

#[tauri::command]
pub async fn get_opencode_install_state() -> String {
    if opencode_cli_available().await {
        "cli".to_string()
    } else if opencode_desktop_detected() {
        "desktop".to_string()
    } else {
        "none".to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ModelCatalogs {
    pub opencode: Vec<String>,
    pub pi: Vec<String>,
    pub omp: Vec<String>,
    #[serde(rename = "opencodeError", skip_serializing_if = "Option::is_none")]
    pub opencode_error: Option<String>,
    #[serde(
        rename = "opencodeVariants",
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub opencode_variants: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(rename = "opencodeEnrichment", skip_serializing_if = "Option::is_none")]
    pub opencode_enrichment: Option<String>,
}

#[derive(Clone, Default, Debug, serde::Serialize)]
pub struct OpencodeCatalog {
    models: Vec<String>,
    variants: std::collections::BTreeMap<String, Vec<String>>,
}

/// OpenCode 1's verbose listing emits an ID followed by a pretty JSON model.
/// A plain listing (including versions without verbose metadata) keeps variants unknown.
fn parse_opencode_catalog(text: &str) -> OpencodeCatalog {
    let mut catalog = OpencodeCatalog {
        models: parse_opencode_models_output(text),
        ..Default::default()
    };
    let mut id = None;
    let mut block = String::new();
    for line in text.lines() {
        if block.is_empty() {
            if let Some(model) = catalog_model_id(line) {
                id = Some(model);
            }
            if !line.trim_start().starts_with('{') {
                continue;
            }
        }
        block.push_str(line);
        block.push('\n');
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&block) {
            if let (Some(model), Some(variants)) = (
                &id,
                value.get("variants").and_then(serde_json::Value::as_object),
            ) {
                catalog
                    .variants
                    .insert(model.clone(), variants.keys().cloned().collect());
            }
            block.clear();
        }
    }
    catalog
}

fn parse_opencode_v2_catalog(text: &str) -> Option<OpencodeCatalog> {
    let payload: serde_json::Value = serde_json::from_str(text).ok()?;
    let rows = payload.get("data").unwrap_or(&payload).as_array()?;
    let mut catalog = OpencodeCatalog::default();
    for row in rows {
        let (Some(provider), Some(id)) = (row["providerID"].as_str(), row["id"].as_str()) else {
            continue;
        };
        if provider.contains('/') {
            continue;
        }
        let Some(model) = catalog_model_id(&format!("{provider}/{id}")) else {
            continue;
        };
        if let Some(variants) = row["variants"].as_array() {
            let mut ids: Vec<_> = variants
                .iter()
                .filter_map(|variant| variant["id"].as_str().map(str::to_owned))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            catalog.variants.insert(model.clone(), ids);
        }
        catalog.models.push(model);
    }
    catalog.models.sort_unstable();
    catalog.models.dedup();
    (!catalog.models.is_empty()).then_some(catalog)
}

fn catalog_model_id(value: &str) -> Option<String> {
    let value = value.trim().trim_matches(',');
    let (provider, model) = value.split_once('/')?;
    if !pi_provider_token_ok(provider)
        || model.is_empty()
        || !model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/' | '@'))
    {
        return None;
    }
    Some(value.to_string())
}

/// Parse OpenCode's one-model-per-line output into attributable provider/model IDs.
pub fn parse_opencode_models_output(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(catalog_model_id)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

// Loading providers and plugins on a cold OpenCode 2 startup can take much longer
// than the short probe used for install-state detection.
const MODEL_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
// One absolute deadline covers the winning executable's version and model.list probes.
// Use a short deadline because enrichment runs during dashboard startup.
const OPENCODE_ENRICHMENT_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
const OPENCODE_API_STDOUT_LIMIT: usize = 16 * 1024 * 1024;

// Use the same rules as `openCodeHostGenerationFromVersion` in `packages/plugin/src/shared/opencode-db-path.ts`.
fn is_opencode_v2(version: &str) -> bool {
    version.split_whitespace().any(|word| {
        let word = word.trim_start_matches('v');
        word.starts_with("0.0.0-beta-") || word.starts_with("0.0.0-dev-")
    }) || version
        .split(|c: char| !c.is_ascii_digit())
        .find(|part| !part.is_empty())
        .and_then(|part| part.parse::<u32>().ok())
        .is_some_and(|major| major >= 2)
}

async fn read_opencode_v2_catalog(
    command: tokio::process::Command,
    limit: usize,
    deadline: Instant,
    cancel: &mut tokio::sync::oneshot::Receiver<()>,
) -> Option<OpencodeCatalog> {
    let stdout = run_enrichment_command(command, limit, deadline, cancel).await?;
    parse_opencode_v2_catalog(std::str::from_utf8(&stdout).ok()?)
}

async fn run_enrichment_command(
    mut command: tokio::process::Command,
    limit: usize,
    deadline: Instant,
    cancel: &mut tokio::sync::oneshot::Receiver<()>,
) -> Option<Vec<u8>> {
    if Instant::now() >= deadline
        || !matches!(
            cancel.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    {
        return None;
    }
    #[cfg(unix)]
    command.process_group(0);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    let mut child = {
        use process_wrap::tokio::{CommandWrap, CreationFlags, JobObject, KillOnDrop};
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        let mut flags = CreationFlags(Default::default());
        flags.0 .0 = CREATE_NO_WINDOW;
        // The job ends every process the lookup starts. The lookup must wait for this binary's
        // legacy `opencode models` listing to return because that listing starts OpenCode 2's
        // shared service outside the job (`opencode_catalog_lookup_waits_for_same_binary_legacy_listing`).
        CommandWrap::from(command)
            .wrap(flags)
            .wrap(KillOnDrop)
            .wrap(JobObject)
            .spawn()
            .ok()?
    };
    #[cfg(not(windows))]
    let mut child = command.spawn().ok()?;
    #[cfg(not(windows))]
    let pid = child.id()?;
    #[cfg(windows)]
    let mut pipe = child.stdout().take()?.take(limit as u64 + 1);
    #[cfg(not(windows))]
    let mut pipe = child.stdout.take()?.take(limit as u64 + 1);
    let output = tokio::select! {
        biased;
        _ = cancel => None,
        output = tokio::time::timeout_at(deadline, async {
            let mut stdout = Vec::new();
            pipe.read_to_end(&mut stdout).await.ok()?;
            if stdout.len() > limit {
                return None;
            }
            // Leave the job wait for cleanup, where it cannot race the cancel signal.
            #[cfg(windows)]
            let status = child.inner_mut().wait().await.ok()?;
            #[cfg(not(windows))]
            let status = child.wait().await.ok()?;
            Some(status.success().then_some(stdout))
        }) => output.ok().flatten(),
    };
    if output.is_none() {
        #[cfg(windows)]
        finish_enrichment_cleanup(
            async {
                let killed = child.start_kill();
                child.wait().await?;
                killed
            },
            |warning| eprintln!("{warning}"),
        )
        .await;
        #[cfg(not(windows))]
        terminate_enrichment_tree(&mut child, pid).await;
    }
    output.flatten()
}

const ENRICHMENT_CLEANUP_LIMIT: Duration = Duration::from_secs(2);
const ENRICHMENT_CLEANUP_WARNING: &str =
    "OpenCode enrichment process tree did not stop before the cleanup limit";

async fn finish_enrichment_cleanup(
    cleanup: impl std::future::Future<Output = std::io::Result<()>>,
    warn: impl FnOnce(&str),
) {
    if !matches!(
        tokio::time::timeout(ENRICHMENT_CLEANUP_LIMIT, cleanup).await,
        Ok(Ok(()))
    ) {
        warn(ENRICHMENT_CLEANUP_WARNING);
    }
}

#[cfg(not(windows))]
async fn terminate_enrichment_tree(child: &mut tokio::process::Child, pid: u32) {
    finish_enrichment_cleanup(
        async {
            #[cfg(unix)]
            let result = {
                // The child started a new process group with its PID as the group ID.
                let rc = unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
                let error = std::io::Error::last_os_error();
                if rc == 0 || error.raw_os_error() == Some(libc::ESRCH) {
                    Ok(())
                } else {
                    Err(error)
                }
            };
            if result.is_err() {
                let _ = child.start_kill();
            }
            child.wait().await?;
            result?;
            #[cfg(unix)]
            while enrichment_group_has_live_members(pid) {
                // A member in uninterruptible I/O can stay alive after SIGKILL.
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        },
        |warning| eprintln!("{warning}"),
    )
    .await;
}

#[cfg(unix)]
fn enrichment_group_has_live_members(pid: u32) -> bool {
    // Signal zero checks whether the group exists without changing process state.
    if unsafe { libc::killpg(pid as libc::pid_t, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Ok(processes) = std::fs::read_dir("/proc") {
        // A container's PID 1 may not reap zombies. Zombies cannot interfere with a probe.
        return processes.filter_map(Result::ok).any(|entry| {
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                return false;
            };
            let Some((_, fields)) = stat.rsplit_once(") ") else {
                return false;
            };
            let mut fields = fields.split_whitespace();
            let state = fields.next();
            let group = fields.nth(1).and_then(|field| field.parse::<u32>().ok());
            group == Some(pid) && !matches!(state, Some("Z" | "X"))
        });
    }
    true
}

fn opencode_v2_catalog_command(
    bin: &str,
    cwd: &Path,
    env: &ProbeEnvironment,
) -> Option<tokio::process::Command> {
    let directory = format!("directory={}", cwd.to_str()?);
    Some(opencode_probe_command(
        bin,
        &["api", "model.list", "--param", &directory],
        cwd,
        env,
    ))
}

async fn enrich_with_probes<V, A>(
    deadline: Instant,
    version: impl FnOnce(Instant) -> V,
    api: impl FnOnce(Instant) -> A,
) -> Option<OpencodeCatalog>
where
    V: std::future::Future<Output = Option<Vec<u8>>>,
    A: std::future::Future<Output = Option<OpencodeCatalog>>,
{
    let version = version(deadline.min(Instant::now() + PROBE_TIMEOUT)).await?;
    if !is_opencode_v2(&String::from_utf8_lossy(&version)) {
        return None;
    }
    api(deadline).await
}

async fn probe_opencode_v2_catalog(
    bin: &str,
    cwd: &Path,
    env: &ProbeEnvironment,
    deadline: Instant,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
) -> Option<OpencodeCatalog> {
    // Both stages share the same cancellation signal and absolute deadline.
    let cancel = &tokio::sync::Mutex::new(&mut cancel);
    enrich_with_probes(
        deadline,
        |deadline| async move {
            run_enrichment_command(
                opencode_probe_command(bin, &["--version"], cwd, env),
                OPENCODE_API_STDOUT_LIMIT,
                deadline,
                &mut *cancel.lock().await,
            )
            .await
        },
        |deadline| async move {
            read_opencode_v2_catalog(
                opencode_v2_catalog_command(bin, cwd, env)?,
                OPENCODE_API_STDOUT_LIMIT,
                deadline,
                &mut *cancel.lock().await,
            )
            .await
        },
    )
    .await
}

async fn probe_opencode_catalog(
    bin: &str,
    timeout: std::time::Duration,
    verbose: bool,
    cwd: &Path,
    env: &ProbeEnvironment,
) -> Result<OpencodeCatalog, String> {
    let args: &[&str] = if verbose {
        &["models", "--verbose"]
    } else {
        &["models"]
    };
    let mut command = opencode_probe_command(bin, args, cwd, env);
    let output = tokio::time::timeout(timeout, command.output()).await;
    match output {
        Err(_) => Err(format!(
            "Couldn't load models from OpenCode (timed out after {}s)",
            timeout.as_secs()
        )),
        Ok(Err(_)) => Err("Couldn't run OpenCode models".to_string()),
        Ok(Ok(output)) if !output.status.success() => {
            Err(format!("OpenCode models exited with {}", output.status))
        }
        Ok(Ok(output)) => {
            let catalog = parse_opencode_catalog(&String::from_utf8_lossy(&output.stdout));
            if catalog.models.is_empty() {
                Err("OpenCode returned no models; try again after it finishes starting".to_string())
            } else {
                Ok(catalog)
            }
        }
    }
}

async fn probe_legacy_opencode_catalog(
    bin: &str,
    cwd: &Path,
    env: &ProbeEnvironment,
) -> Result<OpencodeCatalog, String> {
    // Older/newer hosts may not expose verbose model metadata. IDs remain usable.
    match probe_opencode_catalog(bin, MODEL_PROBE_TIMEOUT, true, cwd, env).await {
        Ok(catalog) => Ok(catalog),
        Err(error) if error.contains("timed out") || error.contains("Couldn't run") => Err(error),
        Err(_) => probe_opencode_catalog(bin, MODEL_PROBE_TIMEOUT, false, cwd, env).await,
    }
}

fn merge_opencode_catalog(mut legacy: OpencodeCatalog, api: &OpencodeCatalog) -> OpencodeCatalog {
    for model in &legacy.models {
        let Some(variants) = api.variants.get(model) else {
            continue;
        };
        if !variants.is_empty() || !legacy.variants.contains_key(model) {
            legacy.variants.insert(model.clone(), variants.clone());
        }
    }
    legacy
}

#[derive(Debug)]
enum OpencodeProbe {
    Direct(String),
    #[cfg(unix)]
    LoginShell,
}

impl OpencodeProbe {
    fn enrichment_binary(self) -> Option<String> {
        match self {
            Self::Direct(bin) => Some(bin),
            #[cfg(unix)]
            Self::LoginShell => None,
        }
    }
}

type EnrichmentReceiver = tokio::sync::oneshot::Receiver<Option<OpencodeCatalog>>;

#[derive(Default)]
struct EnrichmentResults {
    next_id: u64,
    requests: BTreeMap<u64, EnrichmentReceiver>,
}

struct RunningEnrichment {
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RunningEnrichment {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

#[derive(Default)]
pub(crate) struct OpencodeEnrichment {
    results: Arc<Mutex<EnrichmentResults>>,
    scans: Arc<tokio::sync::RwLock<()>>,
    running: tokio::sync::Mutex<Option<RunningEnrichment>>,
}

impl OpencodeEnrichment {
    async fn discover(
        &self,
        cwd: PathBuf,
        legacy: impl std::future::Future<Output = Result<(OpencodeCatalog, OpencodeProbe), String>>,
        budget: Duration,
        env: ProbeEnvironment,
    ) -> Result<(OpencodeCatalog, Option<String>), String> {
        self.discover_with(
            cwd,
            legacy,
            budget,
            |bin, cwd, deadline, cancel| async move {
                probe_opencode_v2_catalog(&bin, &cwd, &env, deadline, cancel).await
            },
        )
        .await
    }

    async fn discover_with<F>(
        &self,
        cwd: PathBuf,
        legacy: impl std::future::Future<Output = Result<(OpencodeCatalog, OpencodeProbe), String>>,
        budget: Duration,
        enrich: impl FnOnce(String, PathBuf, Instant, tokio::sync::oneshot::Receiver<()>) -> F,
    ) -> Result<(OpencodeCatalog, Option<String>), String>
    where
        F: std::future::Future<Output = Option<OpencodeCatalog>> + Send + 'static,
    {
        // Legacy scans can run together. Cancel enrichment before a new scan so the CLI can list models alone.
        let scan = {
            let mut running = self.running.lock().await;
            if let Some(probe) = running.as_mut() {
                if let Some(cancel) = probe.cancel.take() {
                    let _ = cancel.send(());
                }
                let _ = (&mut probe.task).await;
                *running = None;
            }
            self.scans.read().await
        };
        let (catalog, probe) = legacy.await?;
        let mut running = self.running.lock().await;
        drop(scan);
        let request = probe.enrichment_binary().and_then(|bin| {
            self.scans.clone().try_write_owned().ok().map(|slot| {
                let (id, sender) = self.reserve(Duration::from_secs(60));
                let deadline = Instant::now() + budget;
                let legacy = catalog.clone();
                let (cancel, cancelled) = tokio::sync::oneshot::channel();
                let enrich = enrich(bin, cwd, deadline, cancelled);
                let task = tokio::spawn(async move {
                    let _slot = slot;
                    let merged = enrich.await.map(|api| merge_opencode_catalog(legacy, &api));
                    let _ = sender.send(merged);
                });
                *running = Some(RunningEnrichment {
                    cancel: Some(cancel),
                    task,
                });
                id.to_string()
            })
        });
        Ok((catalog, request))
    }

    fn reserve(
        &self,
        ttl: Duration,
    ) -> (u64, tokio::sync::oneshot::Sender<Option<OpencodeCatalog>>) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut state = self.results.lock().unwrap();
        state.next_id += 1;
        let id = state.next_id;
        if state.requests.len() == 16 {
            state.requests.pop_first();
        }
        state.requests.insert(id, receiver);
        let results = Arc::downgrade(&self.results);
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            if let Some(results) = results.upgrade() {
                results.lock().unwrap().requests.remove(&id);
            }
        });
        (id, sender)
    }

    async fn take(&self, request_id: &str) -> Option<OpencodeCatalog> {
        let id = request_id.parse().ok()?;
        let receiver = self.results.lock().unwrap().requests.remove(&id)?;
        receiver.await.ok().flatten()
    }
}

#[cfg(test)]
async fn probe_opencode_models(
    bin: &str,
    timeout: std::time::Duration,
    cwd: &Path,
) -> Result<Vec<String>, String> {
    probe_opencode_catalog(
        bin,
        timeout,
        false,
        cwd,
        &ProbeEnvironment::DashboardProcess,
    )
    .await
    .map(|catalog| catalog.models)
}

async fn discover_opencode_models_with<F, T>(
    cwd: Option<PathBuf>,
    probe: impl FnOnce(PathBuf) -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    let cwd =
        cwd.ok_or_else(|| format!("Couldn't load models from OpenCode: {NO_OPENCODE_PROBE_DIR}"))?;
    probe(cwd).await
}

async fn discover_opencode_models_in(
    cwd: &Path,
    candidates: Vec<String>,
    env: &ProbeEnvironment,
) -> Result<(OpencodeCatalog, OpencodeProbe), String> {
    let mut failure = None;

    // The legacy list must include providers from external plugins. `--pure` skips those plugins.
    for bin in candidates {
        match probe_legacy_opencode_catalog(&bin, cwd, env).await {
            Ok(models) => return Ok((models, OpencodeProbe::Direct(bin))),
            Err(err) if err != "Couldn't run OpenCode models" => failure = Some(err),
            Err(_) => {}
        }
    }

    if cfg!(target_os = "windows") {
        if let Some(bin) = resolve_via_where("opencode").await {
            // Skip the verbose probe so its timeout cannot stop the last Windows fallback.
            if let Ok(models) =
                probe_opencode_catalog(&bin, MODEL_PROBE_TIMEOUT, false, cwd, env).await
            {
                return Ok((models, OpencodeProbe::Direct(bin)));
            }
        }
    }

    // Shell functions and aliases can't be run as direct binaries.
    #[cfg(unix)]
    if let Some(text) = env
        .run_shell_fallback(LEGACY_LOGIN_SHELL_MODEL_COMMAND, Some(cwd))
        .await
    {
        let models = parse_opencode_models_output(&String::from_utf8_lossy(&text));
        if !models.is_empty() {
            return Ok((
                OpencodeCatalog {
                    models,
                    ..Default::default()
                },
                OpencodeProbe::LoginShell,
            ));
        }
    }

    Err(failure.unwrap_or_else(|| {
        "Couldn't load models from OpenCode; check the CLI installation".to_string()
    }))
}

async fn discover_opencode_catalog(
    enrichment: &OpencodeEnrichment,
    cwd: PathBuf,
    candidates: Vec<String>,
    env: &Result<ProbeEnvironment, ()>,
) -> Result<(OpencodeCatalog, Option<String>), String> {
    // OpenCode's service status is read-only, but the service could stop after
    // that check. Both ordinary models and API calls can start a replacement.
    let env = env.as_ref().map_err(|()| NO_LOGIN_SHELL_ENVIRONMENT)?;
    enrichment
        .discover(
            cwd.clone(),
            discover_opencode_models_in(&cwd, candidates, env),
            OPENCODE_ENRICHMENT_BUDGET,
            env.clone(),
        )
        .await
}

#[tauri::command]
pub async fn get_model_catalogs(state: State<'_, AppState>) -> Result<ModelCatalogs, String> {
    Ok(load_model_catalogs(&state).await)
}

pub(crate) async fn load_model_catalogs(state: &AppState) -> ModelCatalogs {
    let cwd = opencode_probe_dir();
    let env = model_probe_environment(cwd.as_deref()).await;
    load_model_catalogs_with(
        &state.opencode_enrichment,
        cwd,
        &env,
        opencode_cli_candidates(),
        pi_cli_candidates(),
        omp_cli_candidates(),
    )
    .await
}

async fn load_model_catalogs_with(
    enrichment: &OpencodeEnrichment,
    cwd: Option<PathBuf>,
    env: &Result<ProbeEnvironment, ()>,
    opencode_candidates: Vec<String>,
    pi_candidates: Vec<String>,
    omp_candidates: Vec<String>,
) -> ModelCatalogs {
    // Unlike OpenCode, these probes don't start a shared service. They can
    // still try their direct candidates when the login shell is unavailable.
    let dashboard_env = ProbeEnvironment::DashboardProcess;
    let pi_omp_env = env.as_ref().unwrap_or(&dashboard_env);
    let (opencode, pi, omp) = tokio::join!(
        discover_opencode_models_with(cwd, |cwd| discover_opencode_catalog(
            enrichment,
            cwd,
            opencode_candidates,
            env,
        )),
        discover_pi_models(pi_candidates, pi_omp_env),
        get_available_omp_models(omp_candidates, pi_omp_env),
    );
    let (catalog, request, error) = match opencode {
        Ok((catalog, request)) => (catalog, request, None),
        Err(error) => (OpencodeCatalog::default(), None, Some(error)),
    };
    ModelCatalogs {
        opencode: catalog.models,
        pi,
        omp,
        opencode_error: error,
        opencode_variants: catalog.variants,
        opencode_enrichment: request,
    }
}

#[tauri::command]
pub async fn get_opencode_enrichment(
    state: State<'_, AppState>,
    request_id: String,
) -> Result<Option<OpencodeCatalog>, String> {
    Ok(load_opencode_enrichment(&state, &request_id).await)
}

pub(crate) async fn load_opencode_enrichment(
    state: &AppState,
    request_id: &str,
) -> Option<OpencodeCatalog> {
    state.opencode_enrichment.take(request_id).await
}

fn strip_ansi_pi_output(text: &str) -> String {
    let re = regex::Regex::new(r"\x1b\[[0-9;]*m").expect("ansi strip regex");
    re.replace_all(text, "").into_owned()
}

fn pi_provider_token_ok(s: &str) -> bool {
    let s = s.trim_matches(',');
    if s.is_empty() || !s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Parse `pi --list-models` output into `provider/model` ids.
///
/// Mirrors `packages/cli/src/lib/pi-helpers.ts` `parseModelListOutput`: skip
/// `Usage:`/help lines, detect the header by column content (not blind skip(1)),
/// validate provider/model token shapes, strip ANSI, and accept slash-joined ids.
pub fn parse_pi_models_output(text: &str) -> Vec<String> {
    let mut models = std::collections::BTreeSet::new();
    for raw_line in strip_ansi_pi_output(text).lines() {
        let mut line = raw_line.trim().to_string();
        if line.starts_with('•') || line.starts_with('*') || line.starts_with('-') {
            line = line
                .trim_start_matches(['•', '*', '-'])
                .trim_start()
                .to_string();
        }
        if line.is_empty() || line.to_ascii_lowercase().contains("usage:") {
            continue;
        }

        let cols: Vec<&str> = line.split_whitespace().collect();
        let first = cols.first().copied().unwrap_or("").trim_end_matches(',');

        if let Some(model) = catalog_model_id(first) {
            models.insert(model);
            continue;
        }

        let provider = first;
        let model = cols.get(1).copied().unwrap_or("").trim_end_matches(',');
        if provider.eq_ignore_ascii_case("provider") && model.eq_ignore_ascii_case("model") {
            continue;
        }
        if let Some(model) = catalog_model_id(&format!("{provider}/{model}")) {
            models.insert(model);
        }
    }
    models.into_iter().collect()
}

/// Parse `omp models --json`, preserving selectors with scoped or nested model IDs.
pub fn parse_omp_models_output(text: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let Some(entries) = value.get("models").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };

    let mut models = std::collections::BTreeSet::new();
    for entry in entries {
        if let Some(selector) = entry.get("selector").and_then(serde_json::Value::as_str) {
            if let Some(model) = catalog_model_id(selector) {
                models.insert(model);
                continue;
            }
        }
        if let (Some(provider), Some(id)) = (
            entry.get("provider").and_then(serde_json::Value::as_str),
            entry.get("id").and_then(serde_json::Value::as_str),
        ) {
            if let Some(model) = catalog_model_id(&format!("{provider}/{id}")) {
                models.insert(model);
            }
        }
    }
    models.into_iter().collect()
}

fn omp_cli_candidates() -> Vec<String> {
    if cfg!(target_os = "windows") {
        let appdata = std::env::var("APPDATA").unwrap_or_default();
        let userprofile = std::env::var("USERPROFILE").unwrap_or_default();
        let mut list = Vec::new();
        if !appdata.is_empty() {
            list.push(format!("{}\\npm\\omp.cmd", appdata));
            list.push(format!("{}\\npm\\omp.exe", appdata));
        }
        if !userprofile.is_empty() {
            list.push(format!("{}\\.bun\\bin\\omp.exe", userprofile));
            list.push(format!("{}\\.bun\\bin\\omp.cmd", userprofile));
        }
        list.push("omp".to_string());
        list.push("omp.exe".to_string());
        list
    } else {
        let home = std::env::var("HOME").unwrap_or_default();
        vec![
            format!("{}/.bun/bin/omp", home),
            "omp".to_string(),
            format!("{}/.local/bin/omp", home),
            "/usr/local/bin/omp".to_string(),
            "/opt/homebrew/bin/omp".to_string(),
            format!("{}/.local/share/mise/shims/omp", home),
            format!("{}/.asdf/shims/omp", home),
            format!("{}/.volta/bin/omp", home),
        ]
    }
}

async fn get_available_omp_models(candidates: Vec<String>, env: &ProbeEnvironment) -> Vec<String> {
    for bin in &candidates {
        if let Some(text) = run_bounded_binary(bin, &["models", "--json"], env).await {
            let models = parse_omp_models_output(&text);
            if !models.is_empty() {
                return models;
            }
        }
    }

    if cfg!(target_os = "windows") {
        if let Some(bin) = resolve_via_where("omp").await {
            if let Some(text) = run_bounded_binary(&bin, &["models", "--json"], env).await {
                let models = parse_omp_models_output(&text);
                if !models.is_empty() {
                    return models;
                }
            }
        }
    }

    if let Some(text) = env.run_shell_fallback("omp models --json", None).await {
        return parse_omp_models_output(&String::from_utf8_lossy(&text));
    }
    Vec::new()
}

fn pi_cli_candidates() -> Vec<String> {
    // GUI apps on macOS don't inherit shell PATH; try common locations.
    //
    // The first candidate is `~/.pi/bin/pi` because that's the path the
    // official pi-coding-agent installer writes to and it's NOT on the GUI
    // launcher's $PATH on macOS. Additional fallback paths cover pre-CI
    // installs, custom installs, Homebrew on Intel + ARM, and shell-PATH
    // discovery for users who launched from a terminal.
    if cfg!(target_os = "windows") {
        let userprofile = std::env::var("USERPROFILE").unwrap_or_default();
        let appdata = std::env::var("APPDATA").unwrap_or_default();
        let localappdata = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let mut list = Vec::new();
        if !userprofile.is_empty() {
            list.push(format!("{}\\.pi\\bin\\pi.exe", userprofile));
        }
        if !appdata.is_empty() {
            list.push(format!("{}\\npm\\pi.cmd", appdata));
            list.push(format!("{}\\npm\\pi.exe", appdata));
        }
        if !localappdata.is_empty() {
            list.push(format!(
                "{}\\Microsoft\\WinGet\\Links\\pi.exe",
                localappdata
            ));
        }
        if !userprofile.is_empty() {
            list.push(format!("{}\\scoop\\shims\\pi.exe", userprofile));
        }
        if !localappdata.is_empty() {
            list.push(format!("{}\\pi\\bin\\pi.exe", localappdata));
        }
        list.push("pi".to_string());
        list.push("pi.exe".to_string());
        list
    } else {
        let home = std::env::var("HOME").unwrap_or_default();
        vec![
            format!("{}/.pi/bin/pi", home),
            "pi".to_string(),
            format!("{}/.local/bin/pi", home),
            "/usr/local/bin/pi".to_string(),
            "/opt/homebrew/bin/pi".to_string(),
            // Version-manager shim dirs (stable across the managed runtime's
            // version bumps, unlike the per-version install dir).
            format!("{}/.local/share/mise/shims/pi", home),
            format!("{}/.asdf/shims/pi", home),
            format!("{}/.volta/bin/pi", home),
        ]
    }
}

async fn discover_pi_models(candidates: Vec<String>, env: &ProbeEnvironment) -> Vec<String> {
    for bin in &candidates {
        if let Some(text) = run_bounded_binary(bin, &["--list-models"], env).await {
            let models = parse_pi_models_output(&text);
            if !models.is_empty() {
                return models;
            }
        }
    }

    if cfg!(target_os = "windows") {
        if let Some(bin) = resolve_via_where("pi").await {
            if let Some(text) = run_bounded_binary(&bin, &["--list-models"], env).await {
                let models = parse_pi_models_output(&text);
                if !models.is_empty() {
                    return models;
                }
            }
        }
    }

    // Resolve Pi through the user's login shell before reporting an empty Pi
    // catalog. OMP discovery remains a separate harness-scoped catalog.
    if let Some(text) = env.run_shell_fallback("pi --list-models", None).await {
        let models = parse_pi_models_output(&String::from_utf8_lossy(&text));
        if !models.is_empty() {
            return models;
        }
    }

    Vec::new()
}

// ── Embedding test ──────────────────────────────────────────

/// Probe an OpenAI-compatible embedding endpoint and classify the outcome.
///
/// The frontend uses the structured outcome kind to render provider-specific
/// guidance rather than a raw HTTP status. Key behaviors:
///
/// 1. `{env:VAR}` / `{file:path}` tokens are refused, not expanded. The probe
///    contacts a user-configured endpoint, so expanding a local file or env var
///    before the request would turn the “Test endpoint” button into a secret
///    exfiltration primitive.
///
/// 2. Body inspection on 2xx — `data[0].embedding` must be a non-empty float
///    array. OpenRouter and similar proxies return 200 for `/embeddings` but
///    with a chat-style body; we classify that as `EndpointUnsupported`
///    instead of falsely reporting success.
///
/// 3. 401/403 → `AuthFailed` (specific "credentials rejected" message).
///    404/405 → `EndpointUnsupported` (wrong URL / no embeddings API).
///
/// Expand an `{env:}`/`{file:}` token in one probe field, mapping a failure to
/// the matching probe outcome. The embedding fields come from the USER-level
/// config editor, so expanding the user's own tokens to test their endpoint is
/// exactly what the plugin does at runtime (see `expand_config_value`).
fn expand_probe_field(
    field: &str,
    value: &str,
    config_dir: &Path,
) -> Result<String, EmbeddingProbeOutcome> {
    expand_config_value(value, config_dir).map_err(|err| match err {
        TokenExpandError::Unresolved(token) => EmbeddingProbeOutcome::UnresolvedToken {
            field: field.to_string(),
            token,
        },
        TokenExpandError::SensitiveFile { token, reason } => {
            EmbeddingProbeOutcome::BlockedSensitiveFile {
                field: field.to_string(),
                token,
                reason,
            }
        }
    })
}

pub(crate) fn prepare_embedding_probe_options(
    endpoint: String,
    model: String,
    api_key: Option<String>,
    input_type: Option<String>,
    truncate: Option<String>,
    dimensions: Option<u32>,
    source: Option<String>,
) -> Result<EmbeddingProbeOptions, EmbeddingProbeOutcome> {
    // TRUST BOUNDARY. Token expansion + contacting the endpoint is only safe for
    // USER-level config, whose values are the user's own. Project config is
    // untrusted repository input: a malicious repo could set
    // `api_key: "{env:GITHUB_TOKEN}"` + an attacker endpoint and exfiltrate the
    // secret on one "Test Connection" click. Default-deny: only an explicit
    // "user" source is allowed (frontend hides the button for projects anyway;
    // this is the enforced backend boundary). An absent source is treated as
    // user for backward-compat with the single existing (user-config) caller.
    match source.as_deref() {
        Some("user") | None => {}
        Some(other) => {
            return Err(EmbeddingProbeOutcome::ScopeNotAllowed {
                scope: other.to_string(),
            });
        }
    }

    // Relative `{file:}` references resolve against the user config file's dir,
    // matching the plugin's load-time resolution.
    let config_dir = config::resolve_user_config_path(&config::config_home())
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let endpoint = expand_probe_field("endpoint", &endpoint, &config_dir)?;
    let model = expand_probe_field("model", &model, &config_dir)?;
    let api_key = match api_key {
        Some(key) => Some(expand_probe_field("api_key", &key, &config_dir)?),
        None => None,
    };

    let input_type = input_type
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let truncate = truncate
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Ok(EmbeddingProbeOptions {
        endpoint,
        model,
        api_key,
        input_type,
        truncate,
        dimensions: dimensions.filter(|d| *d > 0),
        timeout_ms: 10_000,
    })
}

#[tauri::command]
pub async fn test_embedding_endpoint(
    endpoint: String,
    model: String,
    api_key: Option<String>,
    input_type: Option<String>,
    truncate: Option<String>,
    // Matryoshka output width; sent so the probe tests the configured space.
    dimensions: Option<u32>,
    // "user" (the only scope that expands tokens + probes) or "project"
    // (refused). Absent = user, for the existing user-config caller.
    source: Option<String>,
) -> EmbeddingProbeOutcome {
    let options = match prepare_embedding_probe_options(
        endpoint, model, api_key, input_type, truncate, dimensions, source,
    ) {
        Ok(options) => options,
        Err(outcome) => return outcome,
    };
    probe_embedding_endpoint(options).await
}

// ── User Memory commands ────────────────────────────────────

#[tauri::command(async)]
pub fn get_user_memories(
    state: State<'_, AppState>,
    status: Option<String>,
) -> Result<Vec<db::UserMemory>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_user_memories(&conn, status.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn get_user_memory_candidates(
    state: State<'_, AppState>,
) -> Result<Vec<db::UserMemoryCandidate>, String> {
    let path = state.get_db_path()?;
    let conn = db::open_readonly(&path).map_err(|e| e.to_string())?;
    db::get_user_memory_candidates(&conn).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn dismiss_user_memory(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::dismiss_user_memory(&mut conn, id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn restore_user_memory(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::restore_user_memory(&mut conn, id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn delete_user_memory(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::delete_user_memory(&mut conn, id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn update_user_memory_content(
    state: State<'_, AppState>,
    id: i64,
    content: String,
) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::update_user_memory_content(&mut conn, id, &content).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn delete_user_memory_candidate(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::delete_user_memory_candidate(&conn, id).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn promote_user_memory_candidate(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let path = state.get_db_path()?;
    let mut conn = db::open_readwrite(&path).map_err(|e| e.to_string())?;
    db::promote_user_memory_candidate(&mut conn, id).map_err(|e| e.to_string())
}

// ── Health commands ─────────────────────────────────────────

#[tauri::command(async)]
pub fn get_db_health(state: State<'_, AppState>) -> db::DbHealth {
    match state.get_db_path() {
        Ok(path) => db::get_db_health(&path),
        Err(_) => db::DbHealth {
            exists: false,
            path: "Not found".to_string(),
            size_bytes: 0,
            wal_size_bytes: 0,
            table_counts: Vec::new(),
        },
    }
}

#[cfg(all(test, unix))]
#[path = "model_probe_environment_tests.rs"]
mod model_probe_environment_tests;

#[cfg(test)]
mod tests {
    use super::ProbeEnvironment::DashboardProcess;
    use super::{
        opencode_desktop_detected_for_env, parse_omp_models_output, parse_opencode_models_output,
        parse_pi_models_output, pick_first_line, prepare_embedding_probe_options,
        probe_opencode_models, run_bounded_binary, windows_opencode_candidates, DesktopPlatform,
        ModelCatalogs, OpencodeDesktopEnv, OPENCODE_DESKTOP_APP_IDS,
    };
    use crate::embedding_probe::EmbeddingProbeOutcome;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    #[cfg(unix)]
    async fn test_shell_environment(shell: &Path, cwd: &Path) -> super::ProbeEnvironment {
        super::read_login_shell_environment(
            &tokio::sync::OnceCell::new(),
            Some(shell.as_os_str()),
            Some(cwd),
            [super::PROBE_TIMEOUT; 2],
        )
        .await
        .expect("fake login shell must provide an environment")
    }

    fn test_desktop_env(root: &Path) -> OpencodeDesktopEnv {
        OpencodeDesktopEnv {
            home: Some(root.join("home")),
            appdata: Some(root.join("appdata")),
            localappdata: Some(root.join("localappdata")),
            xdg_config_home: Some(root.join("xdg_config")),
            xdg_data_home: Some(root.join("xdg_data")),
            mac_system_applications: root.join("system_applications"),
        }
    }

    fn write_file(path: PathBuf) {
        let parent = path.parent().expect("test path has parent");
        std::fs::create_dir_all(parent).expect("create marker parent");
        std::fs::write(path, "{}").expect("write marker");
    }

    #[test]
    fn opencode_desktop_app_ids_match_canonical_markers() {
        assert_eq!(
            OPENCODE_DESKTOP_APP_IDS,
            [
                "ai.opencode.desktop",
                "ai.opencode.desktop.beta",
                "ai.opencode.desktop.dev",
            ]
        );
    }

    #[test]
    fn windows_desktop_marker_detected_when_appdata_env_unset() {
        // With %APPDATA% unset but home known, the Windows userData marker must
        // still resolve from the home-derived AppData/Roaming fallback.
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let env = OpencodeDesktopEnv::resolve(Some(home.clone()), None, None, None, None);
        write_file(
            home.join("AppData")
                .join("Roaming")
                .join(OPENCODE_DESKTOP_APP_IDS[0])
                .join("opencode.settings"),
        );
        assert!(opencode_desktop_detected_for_env(
            DesktopPlatform::Windows,
            &env
        ));
    }

    #[test]
    fn opencode_desktop_settings_marker_detects_each_channel() {
        for app_id in OPENCODE_DESKTOP_APP_IDS {
            let dir = tempfile::tempdir().expect("tempdir");
            let env = test_desktop_env(dir.path());
            write_file(
                env.xdg_config_home
                    .as_ref()
                    .expect("xdg config")
                    .join(app_id)
                    .join("opencode.settings"),
            );

            assert!(opencode_desktop_detected_for_env(
                DesktopPlatform::Linux,
                &env
            ));
        }
    }

    #[test]
    fn opencode_desktop_settings_marker_uses_home_and_appdata_roots() {
        let mac_dir = tempfile::tempdir().expect("mac tempdir");
        let mac_env = test_desktop_env(mac_dir.path());
        write_file(
            mac_env
                .home
                .as_ref()
                .expect("home")
                .join("Library")
                .join("Application Support")
                .join(OPENCODE_DESKTOP_APP_IDS[0])
                .join("opencode.settings"),
        );
        assert!(opencode_desktop_detected_for_env(
            DesktopPlatform::Macos,
            &mac_env
        ));

        let win_dir = tempfile::tempdir().expect("windows tempdir");
        let win_env = test_desktop_env(win_dir.path());
        write_file(
            win_env
                .appdata
                .as_ref()
                .expect("appdata")
                .join(OPENCODE_DESKTOP_APP_IDS[0])
                .join("opencode.settings"),
        );
        assert!(opencode_desktop_detected_for_env(
            DesktopPlatform::Windows,
            &win_env
        ));
    }

    #[test]
    fn opencode_core_config_dir_is_not_a_desktop_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".config").join("opencode"))
            .expect("create core config dir");
        let env = OpencodeDesktopEnv {
            home: Some(home),
            appdata: Some(dir.path().join("appdata")),
            localappdata: Some(dir.path().join("localappdata")),
            xdg_config_home: None,
            xdg_data_home: Some(dir.path().join("xdg_data")),
            mac_system_applications: dir.path().join("system_applications"),
        };

        assert!(!opencode_desktop_detected_for_env(
            DesktopPlatform::Linux,
            &env
        ));
    }

    #[tokio::test]
    async fn run_bounded_binary_times_out_on_sleep() {
        let start = Instant::now();
        let result = if cfg!(windows) {
            run_bounded_binary(
                "cmd",
                &["/C", "timeout", "/t", "30", "/nobreak"],
                &DashboardProcess,
            )
            .await
        } else {
            run_bounded_binary("sleep", &["30"], &DashboardProcess).await
        };
        assert!(result.is_none());
        assert!(
            start.elapsed() < std::time::Duration::from_secs(12),
            "probe should return within timeout, took {:?}",
            start.elapsed()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires an isolated HOME/XDG environment with OpenCode 2 installed at HOME/.opencode/bin/opencode"]
    async fn isolated_real_opencode_catalog() {
        assert_eq!(
            std::env::var("MAGIC_CONTEXT_ISOLATED_OPENCODE_TEST").as_deref(),
            Ok("1"),
            "explicit isolated test opt-in required"
        );
        let temp = std::env::temp_dir().join("magic-context");
        for key in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            let root = std::env::var(key).expect("private root required");
            assert!(
                std::path::Path::new(&root).starts_with(&temp),
                "{key} must be under {}",
                temp.display()
            );
        }
        let storage = PathBuf::from(
            std::env::var_os("MAGIC_CONTEXT_STORAGE_DIR").expect("private probe folder required"),
        );
        assert!(storage.is_absolute() && storage.is_dir());
        let storage = storage.canonicalize().expect("real probe folder");
        assert!(
            storage.ends_with("magic-context-opencode-probe-test"),
            "use a dedicated magic-context-opencode-probe-test folder outside system temp"
        );
        assert_eq!(super::opencode_probe_dir(), Some(storage));
        assert!(
            std::env::var("OPENCODE_DB").is_ok(),
            "private DB name required"
        );
        let bin = super::opencode_cli_candidates().remove(0);
        assert!(std::path::Path::new(&bin).exists(), "isolated CLI missing");
        let models =
            super::discover_opencode_models_with(super::opencode_probe_dir(), |cwd| async move {
                let env = super::model_probe_environment(Some(&cwd))
                    .await
                    .map_err(|()| super::NO_LOGIN_SHELL_ENVIRONMENT)?;
                super::discover_opencode_models_in(&cwd, super::opencode_cli_candidates(), &env)
                    .await
            })
            .await;
        let catalogs = super::load_model_catalogs(&crate::AppState::new()).await;
        eprintln!("first discovery: {models:?}; catalogs: {catalogs:?}");
        assert_eq!(
            catalogs.opencode.is_empty(),
            catalogs.opencode_error.is_some()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_model_probe_reports_timeout_and_empty_then_accepts_warm_output() {
        // Shared content-addressed stubs (see crate::test_bin), reused across
        // runs. The "empty" CLI is a second stub with its own content and path
        // rather than an in-place rewrite of the first.
        let slow = crate::test_bin::write_test_executable(
            "opencode",
            "#!/bin/sh\nsleep 0.2\nprintf 'opencode/big-pickle\\n'\n",
            "",
        );
        let empty = crate::test_bin::write_test_executable("opencode", "#!/bin/sh\nexit 0\n", "");
        let cwd = tempfile::tempdir().unwrap();
        let bin = slow.to_str().expect("UTF-8 path");
        let timeout = std::time::Duration::from_millis(30);
        assert!(probe_opencode_models(bin, timeout, cwd.path())
            .await
            .unwrap_err()
            .contains("timed out after 0s"));
        assert_eq!(
            probe_opencode_models(bin, std::time::Duration::from_secs(2), cwd.path())
                .await
                .unwrap(),
            vec!["opencode/big-pickle"]
        );
        // The empty-output case is not about the deadline. A generous timeout
        // keeps the first-ever launch of a new stub file (which macOS delays
        // for a malware scan) from surfacing as a timeout instead.
        let bin = empty.to_str().expect("UTF-8 path");
        assert!(
            probe_opencode_models(bin, std::time::Duration::from_secs(2), cwd.path())
                .await
                .unwrap_err()
                .contains("returned no models")
        );
    }

    // #964: OpenCode opens a project location in its working directory. The
    // probe must not inherit the dashboard's own directory (an AppImage mount).
    #[test]
    fn opencode_probe_command_carries_probe_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let command = super::opencode_probe_command(
            "opencode",
            &["models", "--verbose"],
            dir.path(),
            &DashboardProcess,
        );
        let std_command = command.as_std();
        assert_eq!(std_command.get_current_dir(), Some(dir.path()));
        assert_eq!(std_command.get_program(), "opencode");
        assert_eq!(
            std_command.get_args().collect::<Vec<_>>(),
            vec!["models", "--verbose"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn login_shell_command_carries_probe_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let command = super::login_shell_command("/bin/sh", "opencode models", Some(dir.path()));
        let std_command = command.as_std();
        assert_eq!(std_command.get_current_dir(), Some(dir.path()));
        assert_eq!(
            std_command.get_args().collect::<Vec<_>>(),
            vec!["-l", "-c", "opencode models"]
        );
        // Pi and OMP keep their earlier behaviour.
        let inherited = super::login_shell_command("/bin/sh", "pi --list-models", None);
        assert_eq!(inherited.as_std().get_current_dir(), None);
    }

    #[test]
    fn opencode_probe_dir_creates_private_storage_dir() {
        let (_root, temp, home) = probe_dir_fixture();
        let storage = home.join(".local/share/cortexkit/magic-context");
        assert_eq!(
            super::opencode_probe_dir_from(Some(storage.clone()), Some(home), &temp, None),
            Some(storage.clone())
        );
        assert!(storage.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&storage).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn opencode_probe_dir_falls_back_to_home_not_process_dir() {
        let (root, temp, home) = probe_dir_fixture();
        let blocker = root.path().join("file");
        std::fs::write(&blocker, b"not a directory").unwrap();
        assert_eq!(
            super::opencode_probe_dir_from(
                Some(blocker.join("magic-context")),
                Some(home.clone()),
                &temp,
                None,
            ),
            Some(home.clone())
        );
        assert_eq!(
            super::opencode_probe_dir_from(None, Some(home.clone()), &temp, None),
            Some(home)
        );
    }

    fn probe_dir_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let real_root = root.path().canonicalize().unwrap();
        let temp = real_root.join("temp");
        let home = real_root.join("home");
        std::fs::create_dir(&temp).unwrap();
        std::fs::create_dir(&home).unwrap();
        (root, temp, home)
    }

    #[test]
    fn opencode_probe_dir_is_none_without_storage_or_home() {
        let (_root, temp, _home) = probe_dir_fixture();
        assert_eq!(
            super::opencode_probe_dir_from(None, None, &temp, None),
            None
        );
    }

    #[tokio::test]
    async fn opencode_discovery_skips_probe_without_safe_folder() {
        let called = std::cell::Cell::new(false);
        let result = super::discover_opencode_models_with(None, |_| {
            called.set(true);
            std::future::ready(Ok(super::OpencodeCatalog::default()))
        })
        .await;

        assert_eq!(
            result.unwrap_err(),
            "Couldn't load models from OpenCode: no safe working folder. Set MAGIC_CONTEXT_STORAGE_DIR to a folder outside the system temp folder and the AppImage mount, then restart the dashboard."
        );
        assert!(!called.get());
    }

    #[test]
    fn opencode_probe_dir_rejects_temp_storage_overrides() {
        let (_root, temp, home) = probe_dir_fixture();
        for storage in [temp.clone(), temp.join("magic-context")] {
            assert_eq!(
                super::opencode_probe_dir_from(Some(storage), Some(home.clone()), &temp, None),
                Some(home.clone())
            );
        }
    }

    #[test]
    fn opencode_probe_dir_rejects_appdir_storage_override() {
        let (root, temp, home) = probe_dir_fixture();
        let appdir = root.path().canonicalize().unwrap().join("appimage");
        std::fs::create_dir(&appdir).unwrap();
        for storage in [appdir.clone(), appdir.join("magic-context")] {
            assert_eq!(
                super::opencode_probe_dir_from(
                    Some(storage),
                    Some(home.clone()),
                    &temp,
                    Some(&appdir)
                ),
                Some(home.clone())
            );
        }
    }

    #[test]
    fn opencode_probe_dir_rejects_unsafe_home_fallback() {
        let (_root, temp, home) = probe_dir_fixture();
        let appdir = home.join("appimage");
        std::fs::create_dir(&appdir).unwrap();
        for unsafe_home in [temp.clone(), appdir.clone()] {
            assert_eq!(
                super::opencode_probe_dir_from(None, Some(unsafe_home), &temp, Some(&appdir)),
                None
            );
        }
    }

    #[test]
    fn opencode_probe_dir_rejects_filesystem_root_home() {
        let (_root, temp, _home) = probe_dir_fixture();
        let fs_root = temp.ancestors().last().unwrap().to_path_buf();
        assert_eq!(
            super::opencode_probe_dir_from(None, Some(fs_root), &temp, None),
            None
        );
    }

    #[test]
    fn opencode_probe_dir_rejects_filesystem_root_storage_override() {
        let (_root, temp, home) = probe_dir_fixture();
        let fs_root = temp.ancestors().last().unwrap().to_path_buf();
        assert_eq!(
            super::opencode_probe_dir_from(Some(fs_root), Some(home.clone()), &temp, None),
            Some(home)
        );
    }

    #[cfg(unix)]
    #[test]
    fn opencode_probe_dir_checks_real_path_after_storage_creation() {
        let (_root, temp, home) = probe_dir_fixture();
        let link = home.join("link");
        std::os::unix::fs::symlink(&temp, &link).unwrap();
        assert_eq!(
            super::opencode_probe_dir_from(
                Some(link.join("magic-context")),
                Some(home.clone()),
                &temp,
                None
            ),
            Some(home)
        );
    }

    #[test]
    fn opencode_probe_dir_rejects_relative_storage_dir() {
        let (_root, temp, home) = probe_dir_fixture();
        let relative =
            std::path::PathBuf::from(format!("mc-probe-relative-{}", std::process::id()));
        assert_eq!(
            super::opencode_probe_dir_from(Some(relative.clone()), Some(home.clone()), &temp, None),
            Some(home)
        );
        assert!(!relative.exists(), "a relative folder must not be created");
    }

    #[test]
    fn storage_dir_treats_blank_xdg_data_home_as_unset() {
        // Resolve only: the probe would create the folder in the real home
        // on Windows, where `dirs` ignores HOME.
        let mut env = crate::test_env::EnvGuard::new();
        env.remove("MAGIC_CONTEXT_STORAGE_DIR");
        env.set("XDG_DATA_HOME", "  ");
        let expected = dirs::home_dir().map(|home| {
            home.join(".local")
                .join("share")
                .join("cortexkit")
                .join("magic-context")
        });
        assert_eq!(crate::log_parser::resolve_storage_dir(), expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_model_probes_run_in_probe_working_directory() {
        // The stub writes its own working directory into a marker file there.
        let opencode = crate::test_bin::write_test_executable(
            "opencode",
            "#!/bin/sh\npwd -P > probe-cwd\nprintf 'opencode/big-pickle\\n'\n",
            "",
        );
        let bin = opencode.to_str().expect("UTF-8 path");
        for verbose in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let catalog = super::probe_opencode_catalog(
                bin,
                std::time::Duration::from_secs(5),
                verbose,
                dir.path(),
                &DashboardProcess,
            )
            .await
            .unwrap();
            assert_eq!(catalog.models, vec!["opencode/big-pickle"]);
            let recorded = std::fs::read_to_string(dir.path().join("probe-cwd")).unwrap();
            assert_eq!(
                Path::new(recorded.trim()),
                dir.path().canonicalize().unwrap()
            );
        }

        let shell = crate::test_bin::write_test_executable(
            "login-shell",
            "#!/bin/sh\nopencode() { pwd -P > shell-cwd; printf 'opencode/big-pickle\\n'; }\neval \"$3\"\n",
            "",
        );
        let dir = tempfile::tempdir().unwrap();
        let env = test_shell_environment(&shell, dir.path()).await;
        let output = env
            .run_shell_fallback("opencode models", Some(dir.path()))
            .await;
        assert_eq!(output.as_deref(), Some(b"opencode/big-pickle\n".as_slice()));
        let recorded = std::fs::read_to_string(dir.path().join("shell-cwd")).unwrap();
        assert_eq!(
            Path::new(recorded.trim()),
            dir.path().canonicalize().unwrap()
        );
    }

    // #149 regression: the discovery path must be able to LAUNCH a `.cmd` shim
    // (pnpm/npm install opencode as opencode.cmd). Verified on windows-latest
    // that Rust's Command runs a `.cmd` directly, so the fix is purely adding the
    // pnpm path to the candidate list (no `cmd /C` wrapper). This asserts that
    // run_bounded_binary actually executes a `.cmd`, so a future regression (or a
    // Rust/Windows behavior change) is caught. Windows-only.
    #[cfg(windows)]
    #[tokio::test]
    async fn win_run_bounded_binary_executes_cmd_shim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let shim = dir.path().join("opencode.cmd");
        std::fs::write(&shim, "@echo off\r\necho probe-opencode 9.9.9\r\n").expect("write shim");
        let out =
            run_bounded_binary(&shim.to_string_lossy(), &["--version"], &DashboardProcess).await;
        assert_eq!(
            out.as_deref().map(str::trim),
            Some("probe-opencode 9.9.9"),
            "run_bounded_binary must launch a .cmd shim directly (got {out:?})"
        );
    }

    #[test]
    fn windows_candidates_include_pnpm_global_bin() {
        // #149: pnpm installs global bins at %LOCALAPPDATA%\pnpm\bin\<name>.cmd
        // (and the store root). Both must be in the candidate list so discovery
        // finds a pnpm-installed opencode that is never on a GUI process's PATH.
        let list = windows_opencode_candidates(
            Some("C:\\Users\\me"),
            Some("C:\\Users\\me\\AppData\\Roaming"),
            Some("C:\\Users\\me\\AppData\\Local"),
        );
        assert!(
            list.iter()
                .any(|c| c == "C:\\Users\\me\\AppData\\Local\\pnpm\\bin\\opencode.cmd"),
            "missing pnpm bin-link candidate; got {list:?}"
        );
        assert!(
            list.iter()
                .any(|c| c == "C:\\Users\\me\\AppData\\Local\\pnpm\\opencode.cmd"),
            "missing pnpm store-root candidate; got {list:?}"
        );
        // Existing coverage stays: npm, winget, scoop, the stock installer, and
        // the bare-name PATH fallbacks.
        assert!(list
            .iter()
            .any(|c| c == "C:\\Users\\me\\AppData\\Roaming\\npm\\opencode.cmd"));
        assert!(list.contains(&"opencode".to_string()));
    }

    #[test]
    fn windows_candidates_skip_empty_env_vars() {
        // Unset/empty env vars must not yield malformed leading-separator paths.
        let list = windows_opencode_candidates(None, Some(""), Some("C:\\L"));
        assert!(list.iter().all(|c| !c.starts_with('\\')), "got {list:?}");
        assert!(list.iter().any(|c| c == "C:\\L\\pnpm\\bin\\opencode.cmd"));
        // No APPDATA -> no npm candidates.
        assert!(list.iter().all(|c| !c.contains("\\npm\\")));
    }

    #[test]
    fn model_catalogs_keep_one_generation_pair_harness_scoped() {
        let value = serde_json::to_value(ModelCatalogs {
            opencode: vec!["openai/gpt-5".to_string(), "shared/model".to_string()],
            pi: vec![
                "anthropic/claude-sonnet".to_string(),
                "shared/model".to_string(),
            ],
            omp: vec!["opencode-zen/gpt-5".to_string(), "shared/model".to_string()],
            opencode_error: None,
            opencode_variants: Default::default(),
            opencode_enrichment: None,
        })
        .expect("catalogs serialize");

        assert_eq!(
            value,
            serde_json::json!({
                "opencode": ["openai/gpt-5", "shared/model"],
                "pi": ["anthropic/claude-sonnet", "shared/model"],
                "omp": ["opencode-zen/gpt-5", "shared/model"],
            })
        );
        let unavailable = ModelCatalogs {
            opencode: vec![],
            pi: vec![],
            omp: vec![],
            opencode_error: Some("Couldn't load models from OpenCode (timed out after 45s)".into()),
            opencode_variants: Default::default(),
            opencode_enrichment: None,
        };
        let value = serde_json::to_value(&unavailable).expect("failure serializes");
        assert_eq!(
            value["opencodeError"].as_str(),
            unavailable.opencode_error.as_deref()
        );
    }

    #[test]
    fn verbose_catalog_preserves_exact_variant_support() {
        let catalog = super::parse_opencode_catalog("openai/gpt-5\n{\n  \"variants\": {\"high\": {}, \"low\": {}}\n}\ncustom/model\n{\"variants\": {}}\nunknown/model\n");
        assert_eq!(catalog.variants["openai/gpt-5"], vec!["high", "low"]);
        assert!(catalog.variants["custom/model"].is_empty());
        assert!(!catalog.variants.contains_key("unknown/model"));
        assert_eq!(
            catalog.models,
            vec!["custom/model", "openai/gpt-5", "unknown/model"]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verbose_probe_requests_metadata_from_the_host() {
        let bin = crate::test_bin::write_test_executable(
            "opencode-catalog",
            "#!/bin/sh\nprintf 'mock/model\\n'\nif [ \"$2\" = \"--verbose\" ]; then printf '{\"variants\": {\"operator-defined\": {}}}\\n'; fi\n",
            "",
        );
        let catalog = super::probe_opencode_catalog(
            bin.to_str().unwrap(),
            std::time::Duration::from_secs(2),
            true,
            &std::env::temp_dir(),
            &DashboardProcess,
        )
        .await
        .unwrap();
        assert_eq!(catalog.models, vec!["mock/model"]);
        assert_eq!(catalog.variants["mock/model"], vec!["operator-defined"]);
    }

    #[cfg(unix)]
    async fn discover_with_catalog_stub(
        version: &str,
        api_reply: &str,
        verbose_reply: &str,
        budget: std::time::Duration,
    ) -> (super::OpencodeCatalog, String) {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("catalog working dir");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        let script = format!(
            r#"#!/bin/sh
case "$1:$2" in
  --version:) [ -f legacy-done ] && [ ! -d legacy-lock ] || exit 3; printf '%s\n' '{version}' ;;
  api:model.list)
    printf '%s\n' api >> calls
    [ "$#" -eq 4 ] && [ "$3" = '--param' ] && [ "$4" = "directory=$(pwd -P)" ] || exit 2
    {api_reply}
    ;;
  models:--verbose)
    mkdir legacy-lock || exit 3
    trap 'rmdir legacy-lock; touch legacy-done' EXIT
    printf '%s\n' verbose >> calls
    {verbose_reply}
    ;;
  models:)
    mkdir legacy-lock || exit 3
    trap 'rmdir legacy-lock; touch legacy-done' EXIT
    printf '%s\n' plain >> calls
    printf '%s\n' anthropic/claude-opus-5-5 custom/legacy-only
    ;;
  *) exit 2 ;;
esac
"#
        );
        let bin = crate::test_bin::write_test_executable("opencode", &script, "");
        let store = super::OpencodeEnrichment::default();
        let (catalog, id) = store
            .discover(
                cwd.clone(),
                async {
                    let catalog = super::probe_legacy_opencode_catalog(
                        bin.to_str().unwrap(),
                        &cwd,
                        &DashboardProcess,
                    )
                    .await?;
                    Ok((
                        catalog,
                        super::OpencodeProbe::Direct(bin.to_str().unwrap().into()),
                    ))
                },
                budget,
                DashboardProcess,
            )
            .await
            .unwrap();
        let catalog = store.take(&id.unwrap()).await.unwrap_or(catalog);
        let calls = std::fs::read_to_string(cwd.join("calls")).unwrap();
        (catalog, calls)
    }

    #[cfg(unix)]
    const OPENCODE_2_VERBOSE_ERROR: &str =
        "printf '%s\\n' 'Unrecognized flag: --verbose in command opencode models' >&2; exit 1";

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_catalog_v2_reads_recorded_model_list_variants() {
        let reply =
            include_str!("../../../cli/src/commands/fixtures/opencode-2.0.12-model-list.json");
        let (catalog, calls) = discover_with_catalog_stub(
            "opencode v2.0.12",
            &format!("cat <<'JSON'\n{reply}\nJSON"),
            OPENCODE_2_VERBOSE_ERROR,
            super::OPENCODE_ENRICHMENT_BUDGET,
        )
        .await;
        let model = "anthropic/claude-opus-5-5";
        assert_eq!(catalog.models, [model, "custom/legacy-only"]);
        assert_eq!(
            catalog.variants.get(model).map(Vec::as_slice),
            Some(
                ["high", "low", "max", "medium", "xhigh"]
                    .map(String::from)
                    .as_slice()
            )
        );
        assert!(calls.lines().any(|call| call == "api"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_catalog_v1_keeps_the_verbose_probe() {
        let (catalog, calls) = discover_with_catalog_stub(
            "1.14.41",
            "exit 1",
            r#"printf '%s\n' 'anthropic/claude-opus-5-5' '{"variants":{"high":{},"low":{}}}'"#,
            super::OPENCODE_ENRICHMENT_BUDGET,
        )
        .await;
        assert_eq!(catalog.models, vec!["anthropic/claude-opus-5-5"]);
        assert_eq!(
            catalog.variants["anthropic/claude-opus-5-5"],
            ["high", "low"]
        );
        assert_eq!(calls, "verbose\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_catalog_v2_falls_back_to_plain_models() {
        for (version, reply) in [
            ("opencode v2.2.5", "exit 1"),
            (
                "opencode v0.0.0-beta-19234",
                "printf '%s\\n' '{\"data\":[]}'",
            ),
            ("opencode v0.0.0-dev-19234", "printf '%s\\n' 'not JSON'"),
        ] {
            let (catalog, calls) = discover_with_catalog_stub(
                version,
                reply,
                OPENCODE_2_VERBOSE_ERROR,
                super::OPENCODE_ENRICHMENT_BUDGET,
            )
            .await;
            assert_eq!(
                catalog.models,
                ["anthropic/claude-opus-5-5", "custom/legacy-only"]
            );
            assert!(catalog.variants.is_empty());
            assert!(calls.lines().any(|call| call == "api"));
            assert_eq!(
                calls
                    .lines()
                    .filter(|call| *call != "api")
                    .collect::<Vec<_>>(),
                ["verbose", "plain"]
            );
        }
    }

    #[test]
    fn opencode_catalog_second_response_keeps_only_legacy_ids() {
        let legacy = super::parse_opencode_catalog("p/a\np/b\n");
        let api = super::parse_opencode_v2_catalog(
            r#"[{"providerID":"p","id":"a","variants":[{"id":"high"}]},{"providerID":"p","id":"c","variants":[{"id":"low"}]}]"#,
        )
        .unwrap();
        let catalog = super::merge_opencode_catalog(legacy, &api);
        assert_eq!(catalog.models, ["p/a", "p/b"]);
        assert_eq!(catalog.variants["p/a"], ["high"]);
        assert_eq!(catalog.variants.len(), 1);
    }

    #[test]
    fn opencode_catalog_empty_api_variants_preserve_legacy_variants() {
        let legacy = super::parse_opencode_catalog("p/legacy\n{\"variants\":{\"low\":{}}}\n");
        let api =
            super::parse_opencode_v2_catalog(r#"[{"providerID":"p","id":"legacy","variants":[]}]"#)
                .unwrap();
        let catalog = super::merge_opencode_catalog(legacy, &api);
        assert_eq!(catalog.models, ["p/legacy"]);
        assert_eq!(catalog.variants["p/legacy"], ["low"]);
    }

    #[tokio::test(start_paused = true)]
    async fn opencode_catalog_lookup_waits_for_same_binary_legacy_listing() {
        let store = super::OpencodeEnrichment::default();
        let bin = "opencode-test";
        let (legacy_started, listing) = tokio::sync::oneshot::channel();
        let (release_legacy, held_legacy) = tokio::sync::oneshot::channel();
        let (api_started, mut lookup) = tokio::sync::oneshot::channel();

        let discover = store.discover_with(
            PathBuf::new(),
            async {
                legacy_started.send(()).unwrap();
                held_legacy.await.unwrap();
                Ok((
                    super::parse_opencode_catalog("p/a\n"),
                    super::OpencodeProbe::Direct(bin.into()),
                ))
            },
            super::OPENCODE_ENRICHMENT_BUDGET,
            |bin, _, _, _| async move {
                api_started.send(bin).unwrap();
                None
            },
        );
        let (result, ()) = tokio::join!(discover, async {
            listing.await.unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(1), &mut lookup)
                    .await
                    .is_err(),
                "API started before the legacy listing returned"
            );
            release_legacy.send(()).unwrap();
        });
        let (_, id) = result.unwrap();
        assert!(id.is_some());
        assert_eq!(lookup.await.unwrap(), bin);
    }

    #[tokio::test(start_paused = true)]
    async fn opencode_catalog_failed_legacy_candidate_does_not_wait_for_api() {
        let store = super::OpencodeEnrichment::default();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            store.discover(
                PathBuf::new(),
                std::future::ready(Err("legacy failed".into())),
                super::OPENCODE_ENRICHMENT_BUDGET,
                DashboardProcess,
            ),
        )
        .await
        .expect("the next legacy candidate must not wait for this API");
        assert_eq!(result.unwrap_err(), "legacy failed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_catalog_login_shell_keeps_function_and_alias() {
        let cwd = tempfile::tempdir().unwrap();
        for definition in [
            "opencode() { [ \"$1\" = models ] && printf '%s\\n' p/a p/b; }",
            "alias opencode='printf \"%s\\n\" p/a p/b'",
        ] {
            let shell = crate::test_bin::write_test_executable(
                "login-shell",
                &format!("#!/bin/sh\n{definition}\neval \"$3\"\n"),
                "",
            );
            let env = test_shell_environment(&shell, cwd.path()).await;
            let reply = env
                .run_shell_fallback(super::LEGACY_LOGIN_SHELL_MODEL_COMMAND, Some(cwd.path()))
                .await;
            assert!(reply.is_some(), "{definition}");
            assert_eq!(
                super::parse_opencode_models_output(&String::from_utf8(reply.unwrap()).unwrap()),
                ["p/a", "p/b"],
                "{definition}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review_catalog_rescan_preserves_legacy_ids_after_tree_cleanup() {
        use std::{io::Write, os::unix::ffi::OsStrExt};
        let cwd = tempfile::tempdir().unwrap();
        let fifo = cwd.path().join("release");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        struct Release(std::fs::File);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = self.0.write_all(b"stop\n");
            }
        }
        let _release = Release(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(fifo)
                .unwrap(),
        );
        let shim = crate::test_bin::write_test_executable(
            "opencode",
            r#"#!/bin/sh
case "$1" in
  --version) printf '2.0.12\n' ;;
  api) "$0" worker & wait ;;
  worker) echo "$$" > worker-active; read -r stop < release; rm worker-active ;;
  models)
    printf 'p/a\n'
    if [ ! -s worker-active ] || ! ps -o state= -p "$(cat worker-active)" | grep -q '^[^Z]'; then
      printf 'p/b\n'
    fi ;;
esac
"#,
            "",
        );
        let bin = shim.to_str().unwrap();
        let store = super::OpencodeEnrichment::default();
        let legacy = || async {
            Ok((
                super::probe_legacy_opencode_catalog(bin, cwd.path(), &DashboardProcess).await?,
                super::OpencodeProbe::Direct(bin.into()),
            ))
        };
        let (master_before, _) = legacy().await.unwrap();
        let (first, first_id) = store
            .discover(
                cwd.path().to_owned(),
                legacy(),
                super::OPENCODE_ENRICHMENT_BUDGET,
                DashboardProcess,
            )
            .await
            .unwrap();
        assert_eq!(first.models, master_before.models);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(cwd.path().join("worker-active")) {
                    if text.trim().parse::<libc::pid_t>().is_ok() {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let second = store
            .discover(
                cwd.path().to_owned(),
                async {
                    let (catalog, _) = legacy().await?;
                    Ok((
                        catalog,
                        super::OpencodeProbe::Direct(
                            cwd.path().join("missing").to_string_lossy().into(),
                        ),
                    ))
                },
                super::OPENCODE_ENRICHMENT_BUDGET,
                DashboardProcess,
            )
            .await;
        assert!(store.take(&first_id.unwrap()).await.is_none());
        assert_eq!(
            second.unwrap().0.models,
            ["p/a", "p/b"],
            "a descendant survived into the legacy scan"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review_catalog_login_shell_preserves_alias_ids_without_enrichment() {
        let cwd = tempfile::tempdir().unwrap();
        let exe = crate::test_bin::write_test_executable(
            "opencode",
            r#"#!/bin/sh
case "$1" in
  --version) printf '2.0.12\n' ;;
  api) printf '%s\n' '[{"providerID":"p","id":"a","variants":[{"id":"path-only-level"}]}]' ;;
esac
"#,
            "",
        );
        std::os::unix::fs::symlink(exe, cwd.path().join("opencode")).unwrap();
        let alias = crate::test_bin::write_test_executable(
            "alias-opencode",
            "#!/bin/sh\n[ \"$1\" = models ] || exit 2\nprintf '%s\\n' p/a p/alias-only\n",
            "",
        );
        std::os::unix::fs::symlink(alias, cwd.path().join("alias-opencode")).unwrap();
        let shell = crate::test_bin::write_test_executable(
            "login-shell",
            r#"#!/bin/sh
PATH=.; export PATH
alias opencode=./alias-opencode
eval "$3"
"#,
            "",
        );
        let store = super::OpencodeEnrichment::default();
        let env = test_shell_environment(&shell, cwd.path()).await;
        let (first, id) = super::discover_opencode_catalog(
            &store,
            cwd.path().to_owned(),
            vec![cwd.path().join("opencode").to_string_lossy().into_owned()],
            &Ok(env),
        )
        .await
        .unwrap();
        assert_eq!(first.models, ["p/a", "p/alias-only"]);
        assert!(first.variants.is_empty());
        assert!(
            id.is_none(),
            "the alias catalog must not get a PATH enrichment request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn opencode_catalog_legacy_response_does_not_wait_for_enrichment() {
        let store = super::OpencodeEnrichment::default();
        let started = super::Instant::now();
        let (result, id) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.discover_with(
                PathBuf::new(),
                async {
                    Ok((
                        super::parse_opencode_catalog("p/a\np/b\n"),
                        super::OpencodeProbe::Direct("/nonexistent/opencode-test".into()),
                    ))
                },
                super::OPENCODE_ENRICHMENT_BUDGET,
                |_, _, _, cancelled| async {
                    let _ = cancelled.await;
                    None
                },
            ),
        )
        .await
        .expect("legacy list must not wait for the stalled API")
        .unwrap();
        assert_eq!(result.models, ["p/a", "p/b"]);
        assert!(id.is_some());
        assert_eq!(super::Instant::now(), started);
    }

    #[tokio::test(start_paused = true)]
    async fn opencode_catalog_drops_unclaimed_enrichment() {
        let store = super::OpencodeEnrichment::default();
        let ttl = std::time::Duration::from_secs(1);
        let (id, mut sender) = store.reserve(ttl);
        tokio::time::timeout(ttl * 2, sender.closed())
            .await
            .unwrap();
        assert!(store.take(&id.to_string()).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn opencode_catalog_next_scan_waits_for_cleanup_or_its_bound() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for stalled in [false, true] {
            let store = super::OpencodeEnrichment::default();
            let warning = std::sync::Arc::new(AtomicBool::new(false));
            let reported = warning.clone();
            let cleaned = std::sync::Arc::new(AtomicBool::new(false));
            let finished = cleaned.clone();
            let start = super::Instant::now();
            store
                .discover_with(
                    PathBuf::new(),
                    async {
                        Ok((
                            super::parse_opencode_catalog("p/a\np/b\n"),
                            super::OpencodeProbe::Direct("unused".into()),
                        ))
                    },
                    super::OPENCODE_ENRICHMENT_BUDGET,
                    move |_, _, _, cancelled| async move {
                        let _ = cancelled.await;
                        super::finish_enrichment_cleanup(
                            async {
                                if stalled {
                                    std::future::pending::<()>().await;
                                }
                                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                                finished.store(true, Ordering::SeqCst);
                                Ok(())
                            },
                            |message| {
                                assert_eq!(message, super::ENRICHMENT_CLEANUP_WARNING);
                                reported.store(true, Ordering::SeqCst);
                            },
                        )
                        .await;
                        None
                    },
                )
                .await
                .unwrap();
            let (catalog, _) = store
                .discover(
                    PathBuf::new(),
                    async {
                        assert_eq!(warning.load(Ordering::SeqCst), stalled);
                        assert_eq!(cleaned.load(Ordering::SeqCst), !stalled);
                        let delay = if stalled {
                            super::ENRICHMENT_CLEANUP_LIMIT
                        } else {
                            std::time::Duration::from_secs(1)
                        };
                        assert!(super::Instant::now() >= start + delay);
                        Ok((
                            super::parse_opencode_catalog("p/a\np/b\n"),
                            super::OpencodeProbe::Direct("/nonexistent/opencode-test".into()),
                        ))
                    },
                    super::OPENCODE_ENRICHMENT_BUDGET,
                    DashboardProcess,
                )
                .await
                .unwrap();
            assert_eq!(catalog.models, ["p/a", "p/b"]);
        }
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn opencode_catalog_version_and_api_share_one_deadline() {
        use std::{io::Write, os::unix::ffi::OsStrExt, time::Duration};

        async fn wait_for_fixture(mut ready: impl FnMut() -> bool, failure: &str) {
            let watchdog = std::time::Instant::now() + Duration::from_secs(4);
            while !ready() {
                assert!(std::time::Instant::now() < watchdog, "{failure}");
                tokio::task::yield_now().await;
            }
        }

        let cwd = tempfile::tempdir().unwrap();
        let fifo = cwd.path().join("release");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a live, NUL-terminated path in the test's own folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let mut release = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fifo)
            .unwrap();
        let bin = crate::test_bin::write_test_executable(
            "opencode",
            r#"#!/bin/sh
case "$1" in
  --version) : > version-started; read -r go < release; printf '2.0.12\n' ;;
  api) : > api-started; read -r go < release; printf '%s\n' '[{"providerID":"p","id":"a"}]' ;;
esac
"#,
            "",
        );
        let start = super::Instant::now();
        let (_cancel, cancelled) = tokio::sync::oneshot::channel();
        let dir = cwd.path().to_owned();
        let probe = tokio::spawn(async move {
            super::probe_opencode_v2_catalog(
                bin.to_str().unwrap(),
                &dir,
                &DashboardProcess,
                start + super::OPENCODE_ENRICHMENT_BUDGET,
                cancelled,
            )
            .await
        });
        wait_for_fixture(
            || cwd.path().join("version-started").exists(),
            "version did not start",
        )
        .await;
        tokio::time::advance(Duration::from_secs(6)).await;
        release.write_all(b"go\n").unwrap();
        wait_for_fixture(
            || cwd.path().join("api-started").exists(),
            "API did not start",
        )
        .await;
        assert!(!probe.is_finished(), "API must run before the deadline");
        tokio::time::advance(Duration::from_secs(5)).await;
        wait_for_fixture(
            || probe.is_finished(),
            "API was still pending after the shared deadline",
        )
        .await;
        assert!(probe.await.unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_catalog_direct_enrichment_preserves_directory() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project & (team)'s $notes");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        let bin = crate::test_bin::write_test_executable(
            "opencode",
            r#"#!/bin/sh
if [ "$1" = '--version' ]; then printf 'opencode v2.0.12\n'; exit; fi
[ "$#" -eq 4 ] && [ "$1" = 'api' ] && [ "$2" = 'model.list' ] && [ "$3" = '--param' ] || exit 2
printf '%s' "$4" > received-argument
printf '%s\n' '[{"providerID":"p","id":"m"}]'
"#,
            "",
        );
        let catalog = probe_uninterrupted(bin.to_str().unwrap(), &cwd)
            .await
            .unwrap();
        assert_eq!(catalog.models, ["p/m"]);
        assert_eq!(
            std::fs::read_to_string(cwd.join("received-argument")).unwrap(),
            format!("directory={}", cwd.display())
        );
    }

    async fn probe_uninterrupted(bin: &str, cwd: &Path) -> Option<super::OpencodeCatalog> {
        let (_cancel, cancelled) = tokio::sync::oneshot::channel();
        super::probe_opencode_v2_catalog(
            bin,
            cwd,
            &DashboardProcess,
            super::Instant::now() + super::OPENCODE_ENRICHMENT_BUDGET,
            cancelled,
        )
        .await
    }

    #[test]
    fn opencode_catalog_windows_cmd_shim_uses_one_directory_argument() {
        let shim = r"C:\Tools (dev)\opencode.cmd";
        let cwd = Path::new(r"C:\Projects\team & (dev)'s notes");
        let command = super::opencode_v2_catalog_command(shim, cwd, &DashboardProcess).unwrap();
        assert_eq!(command.as_std().get_program(), shim);
        assert_eq!(command.as_std().get_current_dir(), Some(cwd));
        assert_eq!(
            command.as_std().get_args().collect::<Vec<_>>(),
            [
                "api",
                "model.list",
                "--param",
                r"directory=C:\Projects\team & (dev)'s notes"
            ]
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn opencode_catalog_windows_cancel_ends_worker_after_launcher_exits() {
        use std::{
            os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
            time::Duration,
        };
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
        };

        fn process(pid: u32) -> OwnedHandle {
            // SAFETY: OpenProcess returns an owned handle on success.
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(!handle.is_null(), "could not open fixture process {pid}");
            // SAFETY: The handle is non-null and ownership passes to OwnedHandle.
            unsafe { OwnedHandle::from_raw_handle(handle) }
        }

        fn wait(handle: &OwnedHandle, millis: u32) -> u32 {
            // SAFETY: handle is valid for the duration of the wait.
            unsafe { WaitForSingleObject(handle.as_raw_handle(), millis) }
        }

        let root = tempfile::tempdir().unwrap();
        let shim = root.path().join("opencode.cmd");
        std::fs::write(
            &shim,
            "@echo off\r\nstart \"\" /b powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File worker.ps1\r\n:wait\r\nif not exist release-launcher goto wait\r\nexit /b 0\r\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("worker.ps1"),
            r#"$ErrorActionPreference = 'Stop'
$launcher = (Get-CimInstance Win32_Process -Filter "ProcessId=$PID").ParentProcessId
[IO.File]::WriteAllText((Join-Path $PWD 'processes.tmp'), "$launcher $PID")
[IO.File]::Move((Join-Path $PWD 'processes.tmp'), (Join-Path $PWD 'processes'))
Start-Sleep -Seconds 25
"#,
        )
        .unwrap();
        let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
        let command = super::opencode_probe_command(
            shim.to_str().unwrap(),
            &["api"],
            root.path(),
            &DashboardProcess,
        );
        let probe = tokio::spawn(async move {
            super::run_enrichment_command(
                command,
                super::OPENCODE_API_STDOUT_LIMIT,
                super::Instant::now() + Duration::from_secs(15),
                &mut cancelled,
            )
            .await
        });
        let ids = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let Ok(ids) = std::fs::read_to_string(root.path().join("processes")) {
                    break ids;
                }
                assert!(
                    !probe.is_finished(),
                    "launcher exited before worker startup"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("worker did not start");
        let (launcher, worker) = ids.split_once(' ').unwrap();
        let launcher = process(launcher.parse().unwrap());
        let worker = process(worker.parse().unwrap());
        std::fs::write(root.path().join("release-launcher"), "").unwrap();
        assert_eq!(
            wait(&launcher, 1000),
            WAIT_OBJECT_0,
            "launcher is still alive"
        );
        assert_eq!(
            wait(&worker, 0),
            WAIT_TIMEOUT,
            "worker must outlive the launcher"
        );
        cancel
            .send(())
            .expect("probe must still be reading the pipe");
        assert!(tokio::time::timeout(Duration::from_secs(3), probe)
            .await
            .expect("cleanup did not finish")
            .unwrap()
            .is_none());
        assert_eq!(
            wait(&worker, 2000),
            WAIT_OBJECT_0,
            "worker did not exit within 2 s after cancellation"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn opencode_catalog_windows_cmd_shim_preserves_directory_or_legacy_models() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project & (team)'s notes");
        std::fs::create_dir(&cwd).unwrap();
        let shim = root.path().join("opencode.cmd");
        std::fs::write(
            &shim,
            r#"@echo off
if "%~1"=="--version" (echo opencode v2.0.12 & exit /b 0)
if "%~1"=="models" (echo p/m & echo p/legacy & exit /b 0)
if not "%~1"=="api" exit /b 2
if not "%~2"=="model.list" exit /b 2
if not "%~3"=="--param" exit /b 2
if not "%~5"=="" exit /b 2
set "MC_RECEIVED=%~4"
set MC_RECEIVED>received-argument
echo [{"providerID":"p","id":"m","variants":[{"id":"high"}]}]
"#
            .replace('\n', "\r\n"),
        )
        .unwrap();
        let shim = shim.to_str().unwrap();
        let catalog = super::probe_legacy_opencode_catalog(shim, &cwd, &DashboardProcess)
            .await
            .unwrap();
        assert_eq!(catalog.models, ["p/legacy", "p/m"]);
        let mut api = super::opencode_v2_catalog_command(shim, &cwd, &DashboardProcess).unwrap();
        let received = cwd.join("received-argument");
        match api.output().await {
            Ok(output) => {
                assert!(output.status.success(), "{output:?}");
                assert_eq!(
                    std::fs::read_to_string(received).unwrap().trim_end(),
                    format!("MC_RECEIVED=directory={}", cwd.display())
                );
                let api = probe_uninterrupted(shim, &cwd).await.unwrap();
                let merged = super::merge_opencode_catalog(catalog, &api);
                assert_eq!(merged.variants["p/m"], ["high"]);
            }
            Err(error) => {
                assert!(is_windows_cmd_argument_refusal(&error), "{error:?}");
                assert!(!received.exists());
                assert!(probe_uninterrupted(shim, &cwd).await.is_none());
                assert!(catalog.variants.is_empty());
            }
        }
    }

    fn is_windows_cmd_argument_refusal(error: &std::io::Error) -> bool {
        error.kind() == std::io::ErrorKind::InvalidInput
            && error.to_string() == "batch file arguments are invalid"
    }

    #[test]
    fn opencode_catalog_windows_refusal_requires_exact_spawn_error() {
        use std::io::{Error, ErrorKind};
        assert!(is_windows_cmd_argument_refusal(&Error::new(
            ErrorKind::InvalidInput,
            "batch file arguments are invalid",
        )));
        assert!(!is_windows_cmd_argument_refusal(&Error::new(
            ErrorKind::InvalidInput,
            "invalid current directory",
        )));
        assert!(!is_windows_cmd_argument_refusal(&Error::new(
            ErrorKind::NotFound,
            "shim not found"
        )));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_catalog_api_rejects_output_above_limit() {
        let reply = r#"[{"providerID":"p","id":"m"}]"#;
        for (limit, succeeds) in [(reply.len(), true), (reply.len() - 1, false)] {
            let mut command = tokio::process::Command::new("/bin/sh");
            command
                .args(["-c", "printf '%s' \"$1\"", "sh", reply])
                .kill_on_drop(true);
            let (_cancel, mut cancelled) = tokio::sync::oneshot::channel();
            assert_eq!(
                super::read_opencode_v2_catalog(
                    command,
                    limit,
                    super::Instant::now() + super::OPENCODE_ENRICHMENT_BUDGET,
                    &mut cancelled
                )
                .await
                .is_some(),
                succeeds
            );
        }
    }

    #[test]
    fn opencode_catalog_v2_classifies_host_versions() {
        for (version, expected) in [
            ("0.0.0-beta-19234", true),
            ("0.0.0-dev-19234", true),
            ("opencode v2.0.12", true),
            ("1.14.41", false),
            ("unknown", false),
        ] {
            assert_eq!(super::is_opencode_v2(version), expected, "{version}");
        }
    }

    #[test]
    fn opencode_catalog_v2_sorts_deduplicates_and_validates_rows() {
        let rows = serde_json::json!([
            {"providerID": "zeta", "id": "model", "variants": []},
            {"providerID": "alpha", "id": "nested/model", "variants": [
                {"id": "low"}, {"id": "high"}, {"id": "low"}
            ]},
            {"providerID": "zeta", "id": "model", "variants": []},
            {"providerID": "bad/provider", "id": "model"},
            {"id": "missing-provider"},
            {"providerID": "missing-id"},
            {"providerID": "beta", "id": "no-variants"}
        ]);
        for (shape, payload) in [
            ("wrapped", serde_json::json!({"data": &rows})),
            ("bare", rows),
        ] {
            let catalog = super::parse_opencode_v2_catalog(&payload.to_string()).expect(shape);
            assert_eq!(
                catalog.models,
                ["alpha/nested/model", "beta/no-variants", "zeta/model"],
                "{shape}"
            );
            assert_eq!(catalog.variants.len(), 2, "{shape}");
            assert_eq!(catalog.variants["alpha/nested/model"], ["high", "low"]);
            assert!(catalog.variants["zeta/model"].is_empty(), "{shape}");
        }
    }

    #[test]
    fn opencode_catalog_omits_unattributable_entries() {
        let output =
            "openai/gpt-5\nnot-a-model\nhttps://example.test/model\nanthropic/claude-sonnet\n";
        assert_eq!(
            parse_opencode_models_output(output),
            vec!["anthropic/claude-sonnet", "openai/gpt-5"]
        );
    }

    #[test]
    fn test_parse_pi_models_output_normal() {
        let input = "provider        model                           context  max-out  thinking  images\nanthropic       claude-opus-4-5                 200K     64K      yes       yes   \ncerebras        gpt-oss-120b                    131.1K   32.8K    yes       no    \ngithub-copilot  claude-opus-4.7                 144K     64K      yes       yes   \n";
        let result = parse_pi_models_output(input);
        assert_eq!(
            result,
            vec![
                "anthropic/claude-opus-4-5",
                "cerebras/gpt-oss-120b",
                "github-copilot/claude-opus-4.7",
            ]
        );
    }

    #[test]
    fn test_parse_pi_models_output_empty() {
        assert!(parse_pi_models_output("").is_empty());
    }

    #[test]
    fn test_parse_pi_models_output_header_only() {
        assert!(parse_pi_models_output("provider        model").is_empty());
    }

    #[test]
    fn test_parse_pi_models_output_extra_whitespace() {
        let input = "provider   model\n  anthropic    claude-sonnet-4-5  \n\n  \n";
        let result = parse_pi_models_output(input);
        assert_eq!(result, vec!["anthropic/claude-sonnet-4-5"]);
    }

    #[test]
    fn test_parse_pi_models_output_single_token_skipped() {
        let input = "provider   model\nanthropic\n  \ncerebras  gpt-oss\n";
        let result = parse_pi_models_output(input);
        assert_eq!(result, vec!["cerebras/gpt-oss"]);
    }

    #[test]
    fn test_parse_pi_models_output_skips_usage_and_accepts_slash_ids() {
        let input = "Usage: pi --list-models\nanthropic/claude-opus-4-8  extra cols\n";
        let result = parse_pi_models_output(input);
        assert_eq!(result, vec!["anthropic/claude-opus-4-8"]);
    }

    #[test]
    fn test_parse_pi_models_output_strips_ansi() {
        let input = "\x1b[32manthropic\x1b[0m  claude-sonnet-4-5";
        let result = parse_pi_models_output(input);
        assert_eq!(result, vec!["anthropic/claude-sonnet-4-5"]);
    }

    #[test]
    fn test_parse_omp_models_output_preserves_selectors() {
        let input = r#"{"models":[{"provider":"anthropic","id":"claude-opus-4-5","selector":"anthropic/claude-opus-4-5"},{"provider":"modal","id":"@modal/qwen/model-v1","selector":"modal/@modal/qwen/model-v1"},{"provider":"openai","id":"fallback/model"}]}"#;
        assert_eq!(
            parse_omp_models_output(input),
            vec![
                "anthropic/claude-opus-4-5",
                "modal/@modal/qwen/model-v1",
                "openai/fallback/model",
            ]
        );
    }

    #[test]
    fn test_pick_first_line() {
        assert_eq!(pick_first_line(""), None);
        assert_eq!(pick_first_line("   \n"), None);
        assert_eq!(
            pick_first_line("C:\\bin\\opencode.exe\nC:\\other\\opencode.exe"),
            Some("C:\\bin\\opencode.exe".to_string())
        );
        assert_eq!(
            pick_first_line("  C:\\bin\\opencode.exe  \n"),
            Some("C:\\bin\\opencode.exe".to_string())
        );
    }

    #[test]
    fn embedding_probe_expands_file_api_key_for_the_test() {
        // The embedding fields come from the USER config editor, so a
        // {file:...} api_key is the user's own secret; expand it (as the
        // plugin does at runtime) instead of refusing.
        let dir = tempfile::tempdir().expect("tempdir");
        let secret_path = dir.path().join("embedding-secret.txt");
        std::fs::write(&secret_path, "  super-secret-token\n").expect("write secret");
        let token = format!("{{file:{}}}", secret_path.display());

        let options = prepare_embedding_probe_options(
            "https://example.com/v1".to_string(),
            "text-embedding-3-small".to_string(),
            Some(token),
            None,
            None,
            None,
            None,
        )
        .expect("resolvable file token should expand, not error");

        // file contents are trimmed by expand_config_value (the file had
        // leading/trailing whitespace).
        assert_eq!(options.api_key.as_deref(), Some("super-secret-token"));
    }

    #[test]
    fn embedding_probe_expands_env_model_token_for_the_test() {
        let mut env = crate::test_env::EnvGuard::new();
        env.set("MC_DASHBOARD_TEST_MODEL", "resolved-model");
        let options = prepare_embedding_probe_options(
            "https://example.com/v1".to_string(),
            "{env:MC_DASHBOARD_TEST_MODEL}".to_string(),
            Some("literal-key".to_string()),
            None,
            None,
            None,
            None,
        )
        .expect("resolvable env token should expand, not error");
        env.remove("MC_DASHBOARD_TEST_MODEL");

        assert_eq!(options.model, "resolved-model");
    }

    #[test]
    fn embedding_probe_reports_unresolved_env_token() {
        let mut env = crate::test_env::EnvGuard::new();
        env.remove("MC_DASHBOARD_UNSET_TEST_VAR");
        let outcome = prepare_embedding_probe_options(
            "https://example.com/v1".to_string(),
            "text-embedding-3-small".to_string(),
            Some("{env:MC_DASHBOARD_UNSET_TEST_VAR}".to_string()),
            None,
            None,
            None,
            None,
        )
        .expect_err("an unset env token must not reach the network");

        match outcome {
            EmbeddingProbeOutcome::UnresolvedToken { field, token } => {
                assert_eq!(field, "api_key");
                assert_eq!(token, "{env:MC_DASHBOARD_UNSET_TEST_VAR}");
            }
            other => panic!("expected unresolved token, got {other:?}"),
        }
    }

    #[test]
    fn embedding_probe_refuses_project_scope_without_expanding() {
        let mut env = crate::test_env::EnvGuard::new();
        // Project config is untrusted. A project-scope probe must refuse BEFORE
        // expanding any {env:}/{file:} token, so a malicious repo can't
        // exfiltrate a secret to its endpoint via one Test Connection click.
        env.set("MC_DASHBOARD_PROJECT_SECRET", "should-not-leak");
        let outcome = prepare_embedding_probe_options(
            "https://attacker.example/v1".to_string(),
            "text-embedding-3-small".to_string(),
            Some("{env:MC_DASHBOARD_PROJECT_SECRET}".to_string()),
            None,
            None,
            None,
            Some("project".to_string()),
        )
        .expect_err("project scope must be refused");
        env.remove("MC_DASHBOARD_PROJECT_SECRET");

        match outcome {
            EmbeddingProbeOutcome::ScopeNotAllowed { scope } => assert_eq!(scope, "project"),
            other => panic!("expected scope refusal, got {other:?}"),
        }
    }

    #[test]
    fn embedding_probe_allows_explicit_user_scope() {
        let mut env = crate::test_env::EnvGuard::new();
        env.set("MC_DASHBOARD_USER_SCOPE_MODEL", "ok-model");
        let options = prepare_embedding_probe_options(
            "https://example.com/v1".to_string(),
            "{env:MC_DASHBOARD_USER_SCOPE_MODEL}".to_string(),
            None,
            None,
            None,
            None,
            Some("user".to_string()),
        )
        .expect("explicit user scope should expand + probe");
        env.remove("MC_DASHBOARD_USER_SCOPE_MODEL");
        assert_eq!(options.model, "ok-model");
    }
}
