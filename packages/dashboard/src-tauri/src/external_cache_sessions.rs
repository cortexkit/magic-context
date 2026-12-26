use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct JsonlSessionMeta {
    pub session_id: String,
    pub jsonl_path: PathBuf,
    pub cwd: String,
    pub created: i64,
    pub modified: i64,
    pub event_count: u32,
    pub(crate) source_mtime: SystemTime,
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct JsonlCacheEvent {
    pub message_id: String,
    pub session_id: String,
    pub timestamp_ms: i64,
    pub input_tokens: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub total_tokens: i64,
    pub model: Option<String>,
    pub finish: Option<String>,
    pub context_limit: Option<i64>,
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct JsonlSessionDetail {
    pub meta: JsonlSessionMeta,
    pub events: Vec<JsonlCacheEvent>,
}

// Remember files with no usable cache events too, so an unchanged JSONL file
// is not reparsed on every dashboard refresh.
type MetaCache = HashMap<PathBuf, (SystemTime, Option<Arc<JsonlSessionMeta>>)>;
type DirectoryListingCache = HashMap<PathBuf, CachedDirectoryListing>;

#[derive(Default)]
struct DetailCache {
    entries: HashMap<PathBuf, CachedDetail>,
    bytes: usize,
    inserted: u64,
}

struct CachedDetail {
    mtime: SystemTime,
    detail: Option<Arc<JsonlSessionDetail>>,
    bytes: usize,
    inserted: u64,
}

// Each harness has its own budget. Charge for the event vector and its owned
// strings, not the JSONL file size: most lines and fields never reach a timeline.
const MAX_CACHED_DETAIL_BYTES: usize = 8 * 1024 * 1024;

impl DetailCache {
    fn fresh(&self, path: &Path, mtime: SystemTime) -> Option<Option<Arc<JsonlSessionDetail>>> {
        let cached = self.entries.get(path)?;
        (cached.mtime == mtime).then(|| cached.detail.clone())
    }

    fn remove(&mut self, path: &Path) {
        if let Some(cached) = self.entries.remove(path) {
            self.bytes -= cached.bytes;
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(&Path) -> bool) {
        self.entries.retain(|path, cached| {
            if keep(path) {
                true
            } else {
                self.bytes -= cached.bytes;
                false
            }
        });
    }

    fn insert(
        &mut self,
        path: PathBuf,
        mtime: SystemTime,
        detail: Option<Arc<JsonlSessionDetail>>,
    ) {
        let bytes = size_of::<(PathBuf, CachedDetail)>()
            + path.capacity()
            + detail.as_deref().map_or(0, |detail| {
                size_of::<JsonlSessionDetail>()
                    + detail.meta.session_id.capacity()
                    + detail.meta.jsonl_path.capacity()
                    + detail.meta.cwd.capacity()
                    + detail.events.capacity() * size_of::<JsonlCacheEvent>()
                    + detail
                        .events
                        .iter()
                        .map(|event| {
                            event.message_id.capacity()
                                + event.session_id.capacity()
                                + event.model.as_ref().map_or(0, String::capacity)
                                + event.finish.as_ref().map_or(0, String::capacity)
                        })
                        .sum::<usize>()
            });
        self.remove(&path);
        // A single large timeline can be returned without taking over the cache.
        if bytes > MAX_CACHED_DETAIL_BYTES {
            return;
        }
        while self.bytes + bytes > MAX_CACHED_DETAIL_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.inserted)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
        self.inserted += 1;
        self.bytes += bytes;
        self.entries.insert(
            path,
            CachedDetail {
                mtime,
                detail,
                bytes,
                inserted: self.inserted,
            },
        );
    }
}

#[derive(Debug)]
struct CachedDirectoryListing {
    scanned_at: Instant,
    files: Arc<Vec<ScannedJsonlFile>>,
}

#[derive(Debug, Clone)]
struct ScannedJsonlFile {
    path: PathBuf,
    mtime: SystemTime,
}

const DIRECTORY_LISTING_TTL: Duration = Duration::from_secs(5);
const SOURCE_MTIME_CLOCK_SKEW_MS: i64 = 2_000;

static CLAUDE_META_CACHE: OnceLock<RwLock<MetaCache>> = OnceLock::new();
static CLAUDE_DETAIL_CACHE: OnceLock<RwLock<DetailCache>> = OnceLock::new();
static CLAUDE_DIRECTORY_LISTING_CACHE: OnceLock<RwLock<DirectoryListingCache>> = OnceLock::new();
static CLAUDE_TEST_ROOT: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
static CODEX_META_CACHE: OnceLock<RwLock<MetaCache>> = OnceLock::new();
static CODEX_DETAIL_CACHE: OnceLock<RwLock<DetailCache>> = OnceLock::new();
static CODEX_DIRECTORY_LISTING_CACHE: OnceLock<RwLock<DirectoryListingCache>> = OnceLock::new();
static CODEX_TEST_ROOT: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();

fn claude_meta_cache() -> &'static RwLock<MetaCache> {
    CLAUDE_META_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn claude_detail_cache() -> &'static RwLock<DetailCache> {
    CLAUDE_DETAIL_CACHE.get_or_init(|| RwLock::new(DetailCache::default()))
}

fn claude_directory_listing_cache() -> &'static RwLock<DirectoryListingCache> {
    CLAUDE_DIRECTORY_LISTING_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn claude_test_root() -> &'static RwLock<Option<PathBuf>> {
    CLAUDE_TEST_ROOT.get_or_init(|| RwLock::new(None))
}

fn codex_meta_cache() -> &'static RwLock<MetaCache> {
    CODEX_META_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn codex_detail_cache() -> &'static RwLock<DetailCache> {
    CODEX_DETAIL_CACHE.get_or_init(|| RwLock::new(DetailCache::default()))
}

fn codex_directory_listing_cache() -> &'static RwLock<DirectoryListingCache> {
    CODEX_DIRECTORY_LISTING_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn codex_test_root() -> &'static RwLock<Option<PathBuf>> {
    CODEX_TEST_ROOT.get_or_init(|| RwLock::new(None))
}

pub fn claude_code_sessions_root() -> Option<PathBuf> {
    if let Ok(root) = claude_test_root().read() {
        if let Some(path) = root.clone() {
            return Some(path);
        }
    }
    Some(dirs::home_dir()?.join(".claude/projects"))
}

pub fn codex_sessions_root() -> Option<PathBuf> {
    if let Ok(root) = codex_test_root().read() {
        if let Some(path) = root.clone() {
            return Some(path);
        }
    }
    Some(dirs::home_dir()?.join(".codex/sessions"))
}

pub fn scan_claude_code_session_dir() -> Vec<JsonlSessionMeta> {
    let Some(root) = claude_code_sessions_root() else {
        return Vec::new();
    };
    scan_claude_code_session_dir_at(&root)
}

pub fn scan_claude_code_session_dir_at(root: &Path) -> Vec<JsonlSessionMeta> {
    scan_session_dir_at(
        root,
        claude_directory_listing_cache(),
        claude_meta_cache(),
        claude_detail_cache(),
        read_claude_code_session_detail_uncached,
    )
}

pub fn read_claude_code_session_meta(path: &Path) -> Option<JsonlSessionMeta> {
    read_cached_meta(
        path,
        claude_meta_cache(),
        claude_detail_cache(),
        read_claude_code_session_detail_uncached,
    )
}

pub fn read_claude_code_session_detail(path: &Path) -> Option<Arc<JsonlSessionDetail>> {
    read_cached_detail(
        path,
        claude_detail_cache(),
        read_claude_code_session_detail_uncached,
    )
}

pub fn find_claude_code_session_meta(session_id: &str) -> Option<JsonlSessionMeta> {
    scan_claude_code_session_dir()
        .into_iter()
        .find(|meta| meta.session_id == session_id)
}

pub fn find_claude_code_session_path(session_id: &str) -> Option<PathBuf> {
    find_claude_code_session_meta(session_id).map(|meta| meta.jsonl_path)
}

pub fn claude_code_first_event_timestamp(session_id: &str) -> Option<i64> {
    let path = find_claude_code_session_path(session_id)?;
    read_claude_code_session_detail(&path)?
        .events
        .iter()
        .map(|event| event.timestamp_ms)
        .min()
}

pub fn scan_codex_session_dir() -> Vec<JsonlSessionMeta> {
    let Some(root) = codex_sessions_root() else {
        return Vec::new();
    };
    scan_codex_session_dir_at(&root)
}

pub fn scan_codex_session_dir_at(root: &Path) -> Vec<JsonlSessionMeta> {
    scan_session_dir_at(
        root,
        codex_directory_listing_cache(),
        codex_meta_cache(),
        codex_detail_cache(),
        read_codex_session_detail_uncached,
    )
}

pub fn read_codex_session_meta(path: &Path) -> Option<JsonlSessionMeta> {
    read_cached_meta(
        path,
        codex_meta_cache(),
        codex_detail_cache(),
        read_codex_session_detail_uncached,
    )
}

pub fn read_codex_session_detail(path: &Path) -> Option<Arc<JsonlSessionDetail>> {
    read_cached_detail(
        path,
        codex_detail_cache(),
        read_codex_session_detail_uncached,
    )
}

pub fn find_codex_session_meta(session_id: &str) -> Option<JsonlSessionMeta> {
    scan_codex_session_dir()
        .into_iter()
        .find(|meta| meta.session_id == session_id)
}

pub fn find_codex_session_path(session_id: &str) -> Option<PathBuf> {
    find_codex_session_meta(session_id).map(|meta| meta.jsonl_path)
}

pub fn codex_first_event_timestamp(session_id: &str) -> Option<i64> {
    let path = find_codex_session_path(session_id)?;
    read_codex_session_detail(&path)?
        .events
        .iter()
        .map(|event| event.timestamp_ms)
        .min()
}

/// A file's mtime can lag a provider timestamp by a small amount, so leave a
/// margin before treating an incremental anchor as newer than the file.
pub(crate) fn source_file_mtime_is_not_newer_than(
    meta: &JsonlSessionMeta,
    since_timestamp: i64,
) -> bool {
    system_time_ms(meta.source_mtime).saturating_add(SOURCE_MTIME_CLOCK_SKEW_MS) <= since_timestamp
}

fn scan_session_dir_at(
    root: &Path,
    directory: &RwLock<DirectoryListingCache>,
    meta: &RwLock<MetaCache>,
    detail: &RwLock<DetailCache>,
    reader: fn(&Path, SystemTime) -> Option<JsonlSessionDetail>,
) -> Vec<JsonlSessionMeta> {
    cached_jsonl_files(root, directory, meta, detail)
        .iter()
        .filter_map(|file| read_cached_meta_at_mtime(&file.path, file.mtime, meta, detail, reader))
        .collect::<Vec<_>>()
        .tap_sort_newest_first()
}

fn read_cached_meta(
    path: &Path,
    cache: &RwLock<MetaCache>,
    detail: &RwLock<DetailCache>,
    reader: fn(&Path, SystemTime) -> Option<JsonlSessionDetail>,
) -> Option<JsonlSessionMeta> {
    let mtime = file_mtime(path)?;
    read_cached_meta_at_mtime(path, mtime, cache, detail, reader)
}

fn read_cached_meta_at_mtime(
    path: &Path,
    mtime: SystemTime,
    cache: &RwLock<MetaCache>,
    detail: &RwLock<DetailCache>,
    reader: fn(&Path, SystemTime) -> Option<JsonlSessionDetail>,
) -> Option<JsonlSessionMeta> {
    if let Ok(cache) = cache.read() {
        if let Some((cached_mtime, cached)) = cache.get(path) {
            if *cached_mtime == mtime {
                return cached.as_deref().cloned();
            }
        }
    }

    let meta = read_meta_from_detail(path, mtime, detail, reader).map(Arc::new);
    if let Ok(mut cache) = cache.write() {
        cache.insert(path.to_path_buf(), (mtime, meta.clone()));
    }
    meta.as_deref().cloned()
}

fn read_cached_detail(
    path: &Path,
    cache: &RwLock<DetailCache>,
    reader: fn(&Path, SystemTime) -> Option<JsonlSessionDetail>,
) -> Option<Arc<JsonlSessionDetail>> {
    let mtime = file_mtime(path)?;
    read_cached_detail_at_mtime(path, mtime, cache, reader)
}

fn read_cached_detail_at_mtime(
    path: &Path,
    mtime: SystemTime,
    cache: &RwLock<DetailCache>,
    reader: fn(&Path, SystemTime) -> Option<JsonlSessionDetail>,
) -> Option<Arc<JsonlSessionDetail>> {
    if let Ok(cache) = cache.read() {
        if let Some(cached) = cache.fresh(path, mtime) {
            return cached;
        }
    }

    let detail = reader(path, mtime).map(Arc::new);
    if let Ok(mut cache) = cache.write() {
        cache.insert(path.to_path_buf(), mtime, detail.clone());
    }
    detail
}

fn read_meta_from_detail(
    path: &Path,
    mtime: SystemTime,
    cache: &RwLock<DetailCache>,
    reader: fn(&Path, SystemTime) -> Option<JsonlSessionDetail>,
) -> Option<JsonlSessionMeta> {
    if let Ok(cache) = cache.read() {
        if let Some(cached) = cache.fresh(path, mtime) {
            return cached.map(|detail| detail.meta.clone());
        }
    }
    // The parsers resolve the same deduplication and timestamps for both views.
    // Only opening a timeline needs to keep the events between polls.
    reader(path, mtime).map(|detail| detail.meta)
}

fn read_claude_code_session_detail_uncached(
    path: &Path,
    mtime: SystemTime,
) -> Option<JsonlSessionDetail> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut events_by_message_id = HashMap::new();
    let mut session_id = String::new();
    let mut cwd = String::new();

    for (line_index, line) in reader.lines().map_while(Result::ok).enumerate() {
        let Some(entry) = parse_json_line(&line) else {
            continue;
        };
        let Some(event) = claude_code_event_from_entry(&entry) else {
            continue;
        };
        if session_id.is_empty() {
            session_id = event.session_id.clone();
        }
        if cwd.is_empty() {
            cwd = get_optional_string(&entry, "cwd").unwrap_or_default();
        }
        // Claude Code emits one assistant entry for each content block in an API
        // message. The final block carries the message's final token usage.
        events_by_message_id.insert(event.message_id.clone(), (line_index, event));
    }

    if events_by_message_id.is_empty() {
        return None;
    }
    let mut events: Vec<_> = events_by_message_id.into_values().collect();
    events.sort_by_key(|(line_index, event)| (event.timestamp_ms, *line_index));
    let events: Vec<_> = events.into_iter().map(|(_, event)| event).collect();
    if session_id.is_empty() {
        session_id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_string();
    }
    let created = events
        .iter()
        .map(|event| event.timestamp_ms)
        .min()
        .unwrap_or_else(|| system_time_ms(mtime));
    let modified = events
        .iter()
        .map(|event| event.timestamp_ms)
        .max()
        .unwrap_or_else(|| system_time_ms(mtime).max(created));
    let meta = JsonlSessionMeta {
        session_id,
        jsonl_path: path.to_path_buf(),
        cwd,
        created,
        modified,
        event_count: events.len() as u32,
        source_mtime: mtime,
    };
    Some(JsonlSessionDetail { meta, events })
}

fn claude_code_event_from_entry(entry: &Value) -> Option<JsonlCacheEvent> {
    if entry.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    // Claude Code sidechain entries are separate subagent conversations interleaved
    // into the same store; including them would corrupt main-session retention.
    if entry
        .get("isSidechain")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let message = entry.get("message")?;
    let usage = message.get("usage")?;
    let input = get_i64_any(usage, &["input_tokens"]);
    let cache_read = get_i64_any(usage, &["cache_read_input_tokens"]);
    let cache_write = get_i64_any(usage, &["cache_creation_input_tokens"]);
    let output = get_i64_any(usage, &["output_tokens"]);
    let total = input + cache_read + cache_write + output;
    if total == 0 {
        return None;
    }
    Some(JsonlCacheEvent {
        message_id: get_optional_string(message, "id")
            .or_else(|| get_optional_string(entry, "uuid"))?,
        session_id: get_optional_string(entry, "sessionId")?,
        timestamp_ms: parse_ts_ms(entry.get("timestamp"))?,
        input_tokens: input,
        cache_read,
        cache_write,
        total_tokens: total,
        model: get_optional_string(message, "model"),
        finish: get_optional_string(message, "stop_reason"),
        context_limit: None,
    })
}

fn read_codex_session_detail_uncached(
    path: &Path,
    mtime: SystemTime,
) -> Option<JsonlSessionDetail> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut session_id = String::new();
    let mut cwd = String::new();
    let mut created = None;
    let mut events = Vec::new();

    for (line_index, line) in reader.lines().map_while(Result::ok).enumerate() {
        let Some(entry) = parse_json_line(&line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) == Some("session_meta") {
            session_id = codex_session_meta_id(&entry)
                .or_else(|| session_id_from_codex_filename(path))
                .unwrap_or_default();
            cwd = codex_session_meta_cwd(&entry).unwrap_or_default();
            created = parse_ts_ms(entry.get("timestamp"));
            continue;
        }
        let Some(event) = codex_event_from_entry(&entry, &session_id, line_index) else {
            continue;
        };
        events.push(event);
    }

    if session_id.is_empty() {
        session_id = session_id_from_codex_filename(path).unwrap_or_default();
    }
    if session_id.is_empty() || events.is_empty() {
        return None;
    }
    for event in &mut events {
        if event.session_id.is_empty() {
            event.session_id = session_id.clone();
            event.message_id = format!("{}-tc-{}", session_id, event.message_id);
        }
    }
    events.sort_by_key(|event| event.timestamp_ms);
    let first_event = events
        .iter()
        .map(|event| event.timestamp_ms)
        .min()
        .unwrap_or_else(|| system_time_ms(mtime));
    let created = created.unwrap_or(first_event);
    let modified = events
        .iter()
        .map(|event| event.timestamp_ms)
        .max()
        .unwrap_or_else(|| system_time_ms(mtime).max(created));
    let meta = JsonlSessionMeta {
        session_id,
        jsonl_path: path.to_path_buf(),
        cwd,
        created,
        modified,
        event_count: events.len() as u32,
        source_mtime: mtime,
    };
    Some(JsonlSessionDetail { meta, events })
}

fn codex_event_from_entry(
    entry: &Value,
    session_id: &str,
    line_index: usize,
) -> Option<JsonlCacheEvent> {
    if entry.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = entry.get("payload")?;
    if payload.get("type").and_then(Value::as_str) != Some("token_count") {
        return None;
    }
    let info = payload.get("info")?;
    let usage = info.get("last_token_usage")?;
    let raw_input = get_i64_any(usage, &["input_tokens"]);
    let cache_read = get_i64_any(usage, &["cached_input_tokens"]);
    // Codex reports input_tokens as total prompt input including cached tokens.
    // Normalize to the OpenCode shape where `input_tokens` means uncached input.
    let input = raw_input.saturating_sub(cache_read);
    let output = get_i64_any(usage, &["output_tokens"]);
    let total = get_i64_any(usage, &["total_tokens"]).max(input + cache_read + output);
    if total == 0 {
        return None;
    }
    let message_id = if session_id.is_empty() {
        line_index.to_string()
    } else {
        format!("{}-tc-{}", session_id, line_index)
    };
    Some(JsonlCacheEvent {
        message_id,
        session_id: session_id.to_string(),
        timestamp_ms: parse_ts_ms(entry.get("timestamp"))?,
        input_tokens: input,
        cache_read,
        cache_write: 0,
        total_tokens: total,
        model: get_optional_string(info, "model"),
        finish: None,
        context_limit: get_i64_any_optional(info, &["model_context_window"]),
    })
}

fn codex_session_meta_id(entry: &Value) -> Option<String> {
    entry
        .get("payload")
        .and_then(|payload| get_optional_string_any(payload, &["id", "session_id", "sessionId"]))
        .or_else(|| get_optional_string_any(entry, &["session_id", "sessionId", "id"]))
}

fn codex_session_meta_cwd(entry: &Value) -> Option<String> {
    entry
        .get("payload")
        .and_then(|payload| get_optional_string_any(payload, &["cwd", "worktree", "directory"]))
        .or_else(|| get_optional_string_any(entry, &["cwd", "worktree", "directory"]))
}

fn session_id_from_codex_filename(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .map(ToString::to_string)
}

fn cached_jsonl_files(
    root: &Path,
    cache: &RwLock<DirectoryListingCache>,
    meta: &RwLock<MetaCache>,
    detail: &RwLock<DetailCache>,
) -> Arc<Vec<ScannedJsonlFile>> {
    let now = Instant::now();
    if let Ok(cache) = cache.read() {
        if let Some(cached) = cache.get(root) {
            if now.duration_since(cached.scanned_at) < DIRECTORY_LISTING_TTL {
                return Arc::clone(&cached.files);
            }
        }
    }

    let files = Arc::new(scan_jsonl_files(root));
    let listed: HashSet<_> = files.iter().map(|file| file.path.as_path()).collect();
    // A skipped or unreadable directory is not proof of deletion. Check only
    // unlisted candidates under this root, leaving other scans' entries alone.
    let keep = |path: &Path| {
        !path.starts_with(root)
            || listed.contains(path)
            || !fs::metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    };
    if let Ok(mut meta) = meta.write() {
        meta.retain(|path, _| keep(path));
    }
    if let Ok(mut detail) = detail.write() {
        detail.retain(keep);
    }
    if let Ok(mut cache) = cache.write() {
        cache.insert(
            root.to_path_buf(),
            CachedDirectoryListing {
                scanned_at: now,
                files: Arc::clone(&files),
            },
        );
    }
    files
}

fn scan_jsonl_files(root: &Path) -> Vec<ScannedJsonlFile> {
    if !root.exists() {
        return Vec::new();
    }
    let mut files = Vec::new();
    let mut visited = HashSet::new();
    visit_jsonl_files(root, &mut visited, &mut files);
    files
}

fn visit_jsonl_files(
    root: &Path,
    visited: &mut HashSet<PathBuf>,
    files: &mut Vec<ScannedJsonlFile>,
) {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            visit_jsonl_files(&path, visited, files);
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            let Some(mtime) = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
            else {
                continue;
            };
            files.push(ScannedJsonlFile { path, mtime });
        }
    }
}

trait SortNewestFirst {
    fn tap_sort_newest_first(self) -> Self;
}

impl SortNewestFirst for Vec<JsonlSessionMeta> {
    fn tap_sort_newest_first(mut self) -> Self {
        self.sort_by_key(|meta| std::cmp::Reverse(meta.modified));
        self
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn system_time_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_json_line(line: &str) -> Option<Value> {
    serde_json::from_str(line).ok()
}

fn parse_ts_ms(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .map(|dt| dt.timestamp_millis())
            .ok()
            .or_else(|| s.parse::<i64>().ok()),
        _ => None,
    }
}

fn get_i64_any(value: &Value, keys: &[&str]) -> i64 {
    get_i64_any_optional(value, keys).unwrap_or(0)
}

fn get_i64_any_optional(value: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_i64)
            .or_else(|| value.get(*key).and_then(Value::as_u64).map(|n| n as i64))
    })
}

fn get_optional_string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn get_optional_string_any(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| get_optional_string(value, key))
}

#[cfg(test)]
pub fn clear_caches_for_tests() {
    for cache in [claude_meta_cache(), codex_meta_cache()] {
        if let Ok(mut cache) = cache.write() {
            cache.clear();
        }
    }
    for cache in [claude_detail_cache(), codex_detail_cache()] {
        if let Ok(mut cache) = cache.write() {
            *cache = DetailCache::default();
        }
    }
    for cache in [
        claude_directory_listing_cache(),
        codex_directory_listing_cache(),
    ] {
        if let Ok(mut cache) = cache.write() {
            cache.clear();
        }
    }
    if let Ok(mut root) = claude_test_root().write() {
        *root = None;
    }
    if let Ok(mut root) = codex_test_root().write() {
        *root = None;
    }
}

#[cfg(test)]
pub fn set_claude_code_test_root_for_tests(path: PathBuf) {
    if let Ok(mut root) = claude_test_root().write() {
        *root = Some(path);
    }
}

#[cfg(test)]
pub fn set_codex_test_root_for_tests(path: PathBuf) {
    if let Ok(mut root) = codex_test_root().write() {
        *root = Some(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fmt::Write as _;

    fn write_fixture(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn parses_claude_code_usage_and_skips_sidechains() {
        clear_caches_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("-tmp-proj/session-1.jsonl");
        write_fixture(
            &path,
            r#"{"type":"assistant","uuid":"cc-block-1","sessionId":"cc-session","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp/proj","isSidechain":false,"message":{"id":"msg-shared","model":"claude-sonnet-4-20250514","usage":{"input_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":25,"output_tokens":5}}}
{"type":"assistant","uuid":"cc-block-2","sessionId":"cc-session","timestamp":"2026-01-01T00:00:01.000Z","cwd":"/tmp/proj","isSidechain":false,"message":{"id":"msg-shared","model":"claude-sonnet-4-20250514","stop_reason":"end_turn","usage":{"input_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":25,"output_tokens":10}}}
{"type":"assistant","uuid":"cc-main-2","sessionId":"cc-session","timestamp":"2026-01-01T00:00:02.000Z","cwd":"/tmp/proj","isSidechain":false,"message":{"id":"msg-bystander","model":"claude-sonnet-4-20250514","stop_reason":"end_turn","usage":{"input_tokens":3,"cache_read_input_tokens":4,"cache_creation_input_tokens":0,"output_tokens":2}}}
{"type":"assistant","uuid":"cc-side-1","sessionId":"cc-session","timestamp":"2026-01-01T00:00:03.000Z","cwd":"/tmp/proj","isSidechain":true,"message":{"id":"msg-sidechain","model":"claude-sonnet-4-20250514","usage":{"input_tokens":1,"cache_read_input_tokens":2,"cache_creation_input_tokens":3,"output_tokens":4}}}
{"type":"assistant","uuid":"cc-zero","sessionId":"cc-session","timestamp":"2026-01-01T00:00:04.000Z","cwd":"/tmp/proj","isSidechain":false,"message":{"id":"msg-zero","model":"claude-sonnet-4-20250514","usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}}
"#,
        );

        let detail = read_claude_code_session_detail(&path).unwrap();
        assert_eq!(detail.meta.session_id, "cc-session");
        // Keep request dedup keyed by message.id: the fixture has two content-block rows
        // for msg-shared plus one bystander, so removing dedup raises the count to three.
        assert_eq!(detail.events.len(), 2);
        assert_eq!(
            detail
                .events
                .iter()
                .map(|event| event.message_id.as_str())
                .collect::<HashSet<_>>(),
            HashSet::from(["msg-shared", "msg-bystander"])
        );

        let shared = &detail.events[0];
        assert_eq!(shared.message_id, "msg-shared");
        assert_eq!(shared.input_tokens, 10);
        assert_eq!(shared.cache_read, 100);
        assert_eq!(shared.cache_write, 25);
        assert_eq!(shared.total_tokens, 145);
        assert_eq!(shared.finish.as_deref(), Some("end_turn"));

        let bystander = &detail.events[1];
        assert_eq!(bystander.message_id, "msg-bystander");
        assert_eq!(bystander.total_tokens, 9);
    }

    #[test]
    fn parses_codex_token_counts_with_input_normalization() {
        clear_caches_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("2026/01/01/rollout-2026-01-01T000000Z-codex-session.jsonl");
        write_fixture(
            &path,
            r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"id":"codex-session","cwd":"/tmp/proj"}}
{"timestamp":"2026-01-01T00:00:01.000Z","type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":200000,"last_token_usage":{"input_tokens":1500,"cached_input_tokens":1200,"output_tokens":50,"total_tokens":1550}}}}
"#,
        );

        let detail = read_codex_session_detail(&path).unwrap();
        assert_eq!(detail.meta.session_id, "codex-session");
        assert_eq!(detail.events.len(), 1);
        let event = &detail.events[0];
        assert_eq!(event.message_id, "codex-session-tc-1");
        assert_eq!(event.input_tokens, 300);
        assert_eq!(event.cache_read, 1200);
        assert_eq!(event.cache_write, 0);
        assert_eq!(event.total_tokens, 1550);
        assert_eq!(event.context_limit, Some(200000));
    }

    #[test]
    fn warm_detail_reads_share_the_cached_arc() {
        clear_caches_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project/session.jsonl");
        write_fixture(
            &path,
            r#"{"type":"assistant","uuid":"cc-main-1","sessionId":"cc-session","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp/proj","isSidechain":false,"message":{"usage":{"input_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":25,"output_tokens":5}}}
"#,
        );

        let first = read_claude_code_session_detail(&path).unwrap();
        let second = read_claude_code_session_detail(&path).unwrap();

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.events[0].message_id, "cc-main-1");
    }

    #[test]
    fn external_listing_retains_no_timeline_bytes_and_prunes_rotated_paths() {
        for (is_claude, reader) in [
            (
                true,
                read_claude_code_session_detail_uncached
                    as fn(&Path, SystemTime) -> Option<JsonlSessionDetail>,
            ),
            (false, read_codex_session_detail_uncached),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("archive");
            for n in 0..1_000 {
                let id = format!("session-{n}");
                let timestamp = format!("2026-01-01T00:{:02}:{:02}.000Z", n / 60, n % 60);
                let mut lines = String::new();
                if !is_claude {
                    writeln!(
                        lines,
                        "{}",
                        json!({
                            "timestamp": timestamp, "type": "session_meta",
                            "payload": { "id": id, "cwd": "/tmp/proj" }
                        })
                    )
                    .unwrap();
                }
                for event in 0..16 {
                    let line = if is_claude {
                        // Pairs are content blocks for the same message. The last
                        // block, not the first, must contribute to timeline totals.
                        json!({
                            "type": "assistant", "sessionId": id, "timestamp": timestamp,
                            "cwd": "/tmp/proj", "message": {
                                "id": format!("msg-{}", event / 2), "usage": {
                                    "input_tokens": event, "cache_read_input_tokens": 100, "output_tokens": 5
                                }
                            }
                        })
                    } else {
                        json!({
                            "timestamp": timestamp, "type": "event_msg", "payload": {
                                "type": "token_count", "info": {
                                    "model_context_window": 200000, "last_token_usage": {
                                        "input_tokens": 1500, "cached_input_tokens": 1200,
                                        "output_tokens": event, "total_tokens": 1500 + event
                                    }
                                }
                            }
                        })
                    };
                    writeln!(lines, "{line}").unwrap();
                }
                write_fixture(&root.join(format!("{id}.jsonl")), &lines);
            }
            let negative = root.join("no-events.jsonl");
            write_fixture(&negative, "not an event\n");
            let reference = scan_jsonl_files(&root)
                .iter()
                .filter_map(|file| reader(&file.path, file.mtime).map(|detail| detail.meta))
                .collect::<Vec<_>>()
                .tap_sort_newest_first();
            let directory = RwLock::new(HashMap::new());
            let meta = RwLock::new(HashMap::new());
            let detail = RwLock::new(DetailCache::default());
            let list = || scan_session_dir_at(&root, &directory, &meta, &detail, reader);

            assert_eq!(reference.len(), 1_000);
            assert_eq!(list(), reference);
            assert_eq!(detail.read().unwrap().bytes, 0);
            assert_eq!(meta.read().unwrap().len(), 1_001);
            for item in [&reference[0], &reference[499], &reference[999]] {
                let expected = reader(&item.jsonl_path, item.source_mtime).unwrap();
                let timeline = read_cached_detail(&item.jsonl_path, &detail, reader).unwrap();
                assert_eq!(*timeline, expected);
                assert_eq!(timeline.events.len(), if is_claude { 8 } else { 16 });
                assert_eq!(
                    timeline
                        .events
                        .iter()
                        .map(|event| event.total_tokens)
                        .sum::<i64>(),
                    if is_claude { 904 } else { 24_120 }
                );
            }

            let removed = &reference[0].jsonl_path;
            let held = read_cached_detail(removed, &detail, reader).unwrap();
            assert_eq!(Arc::strong_count(&held), 2);
            fs::rename(removed, removed.with_extension("old")).unwrap();
            fs::remove_file(&negative).unwrap();
            directory.write().unwrap().clear();
            assert_eq!(list(), reference[1..]);
            assert_eq!(Arc::strong_count(&held), 1);
            assert_eq!(meta.read().unwrap().len(), 999);
            assert_eq!(detail.read().unwrap().entries.len(), 2);
        }
    }

    #[test]
    fn external_timeline_cache_evicts_by_bytes_and_does_not_keep_oversized_details() {
        fn timeline(path: &Path, mtime: SystemTime) -> Option<JsonlSessionDetail> {
            let id = path.to_str()?.to_owned();
            let mib = if id == "oversized" { 9 } else { 3 };
            Some(JsonlSessionDetail {
                meta: JsonlSessionMeta {
                    session_id: id.clone(),
                    jsonl_path: path.to_path_buf(),
                    cwd: String::new(),
                    created: 0,
                    modified: 0,
                    event_count: 1,
                    source_mtime: mtime,
                },
                events: vec![JsonlCacheEvent {
                    message_id: "m".into(),
                    session_id: id,
                    timestamp_ms: 0,
                    input_tokens: 100,
                    cache_read: 0,
                    cache_write: 0,
                    total_tokens: 100,
                    model: Some("x".repeat(mib * 1024 * 1024)),
                    finish: None,
                    context_limit: None,
                }],
            })
        }

        let cache = RwLock::new(DetailCache::default());
        let cached = |id, mtime| {
            read_cached_detail_at_mtime(Path::new(id), mtime, &cache, timeline).unwrap()
        };
        let first = cached("first", UNIX_EPOCH);
        let second = cached("second", UNIX_EPOCH);
        assert!(Arc::ptr_eq(&second, &cached("second", UNIX_EPOCH)));
        let third = cached("third", UNIX_EPOCH);
        assert_eq!(Arc::strong_count(&first), 1);
        assert_eq!(Arc::strong_count(&second), 2);
        assert_eq!(Arc::strong_count(&third), 2);

        let oversized = cached("oversized", UNIX_EPOCH);
        assert_eq!(Arc::strong_count(&oversized), 1);
        assert_eq!(Arc::strong_count(&second), 2);

        let changed = cached("third", UNIX_EPOCH + Duration::from_secs(1));
        assert_eq!(Arc::strong_count(&third), 1);
        assert_eq!(Arc::strong_count(&changed), 2);
        assert_eq!(cache.read().unwrap().entries.len(), 2);
        assert!(cache.read().unwrap().bytes <= MAX_CACHED_DETAIL_BYTES);
    }
}
