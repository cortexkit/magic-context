use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize)]
pub struct AntigravitySessionMeta {
    pub session_id: String,
    pub transcript_path: PathBuf,
    pub cwd: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub title: String,
    pub message_count: u32,
    #[serde(skip)]
    pub has_usage_event: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AntigravityMessage {
    pub entry_id: String,
    pub timestamp_ms: i64,
    pub role: String,
    pub text_preview: String,
    pub raw_json: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct AntigravityCacheEvent {
    pub message_id: String,
    pub timestamp_ms: i64,
    pub created_at: Option<String>,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub model: Option<String>,
    pub finish: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AntigravitySessionDetail {
    pub meta: AntigravitySessionMeta,
    pub messages: Vec<AntigravityMessage>,
    pub cache_events: Vec<AntigravityCacheEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    len: u64,
}

type MetaCache = HashMap<PathBuf, (FileStamp, Arc<AntigravitySessionMeta>)>;
type DetailCache = HashMap<PathBuf, (FileStamp, Arc<AntigravitySessionDetail>)>;

static META_CACHE: OnceLock<RwLock<MetaCache>> = OnceLock::new();
static DETAIL_CACHE: OnceLock<RwLock<DetailCache>> = OnceLock::new();
static TEST_ROOTS: OnceLock<RwLock<Option<Vec<PathBuf>>>> = OnceLock::new();
static METADATA_WRAPPER_RE: OnceLock<Regex> = OnceLock::new();

const MAX_CACHED_DETAILS: usize = 16;

fn meta_cache() -> &'static RwLock<MetaCache> {
    META_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn detail_cache() -> &'static RwLock<DetailCache> {
    DETAIL_CACHE.get_or_init(|| RwLock::new(DetailCache::new()))
}

fn test_roots() -> &'static RwLock<Option<Vec<PathBuf>>> {
    TEST_ROOTS.get_or_init(|| RwLock::new(None))
}

fn metadata_wrapper_re() -> &'static Regex {
    METADATA_WRAPPER_RE.get_or_init(|| {
        Regex::new(
            r"(?s)<ADDITIONAL_METADATA>.*?</ADDITIONAL_METADATA>|<USER_SETTINGS_CHANGE>.*?</USER_SETTINGS_CHANGE>",
        )
        .expect("valid metadata wrapper regex")
    })
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .or_else(dirs::home_dir)
}

pub fn antigravity_brain_roots() -> Vec<PathBuf> {
    if let Some(paths) = test_roots().read().ok().and_then(|roots| roots.clone()) {
        return paths;
    }
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    vec![
        home.join(".gemini").join("antigravity").join("brain"),
        home.join(".gemini").join("antigravity-cli").join("brain"),
        home.join(".gemini").join("antigravity-ide").join("brain"),
    ]
}

/// Strip Antigravity XML wrappers (`<USER_REQUEST>`, `<ADDITIONAL_METADATA>`,
/// `<USER_SETTINGS_CHANGE>`) and normalize whitespace.
pub fn clean_antigravity_user_input(raw: &str) -> String {
    let text = if let Some(start) = raw.find("<USER_REQUEST>") {
        let after = &raw[start + "<USER_REQUEST>".len()..];
        match after.find("</USER_REQUEST>") {
            Some(end) => after[..end].to_string(),
            None => after.to_string(),
        }
    } else {
        metadata_wrapper_re().replace_all(raw, "").into_owned()
    };
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_injected_magic_context(raw: &str, cleaned: &str) -> bool {
    [raw, cleaned].iter().any(|text| {
        text.contains("<magic-context")
            || text.contains("<project-memory")
            || text.contains("<ctx-search-hint")
            || text.contains("<session-history")
    })
}

fn normalize_preview(text: &str, max_chars: usize) -> String {
    let normalized: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let joined = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(max_chars).collect()
}

fn parse_timestamp_ms(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text)
            .map(|dt| dt.timestamp_millis())
            .ok()
            .or_else(|| text.parse::<i64>().ok()),
        _ => None,
    }
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = fs::metadata(path).ok()?;
    Some(FileStamp {
        modified: metadata.modified().ok()?,
        len: metadata.len(),
    })
}

fn system_time_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn read_jsonl_lines(path: &Path) -> Vec<String> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|line| !line.trim().is_empty())
        .collect()
}

fn parse_json_line(line: &str) -> Option<Value> {
    serde_json::from_str(line).ok()
}

struct ParsedTranscript {
    title: String,
    message_count: u32,
    has_usage_event: bool,
    first_timestamp_ms: Option<i64>,
    last_timestamp_ms: Option<i64>,
    messages: Vec<AntigravityMessage>,
    cache_events: Vec<AntigravityCacheEvent>,
}

fn parse_transcript(path: &Path) -> ParsedTranscript {
    let lines = read_jsonl_lines(path);
    let full_path = path.parent().map(|dir| dir.join("transcript_full.jsonl"));
    let mut full_lines: Option<Vec<String>> = None;
    let mut title: Option<String> = None;
    let mut message_count = 0u32;
    let mut has_usage_event = false;
    let mut first_timestamp_ms: Option<i64> = None;
    let mut last_timestamp_ms: Option<i64> = None;
    let mut messages = Vec::new();
    let mut cache_events = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let Some(mut step) = parse_json_line(line) else {
            continue;
        };
        let truncated = step
            .get("truncated_fields")
            .and_then(Value::as_array)
            .is_some_and(|fields| !fields.is_empty());
        let initial_type = step.get("type").and_then(Value::as_str).unwrap_or("");
        if truncated && matches!(initial_type, "USER_INPUT" | "PLANNER_RESPONSE") {
            if let Some(full_path) = full_path.as_deref() {
                if full_lines.is_none() {
                    full_lines = full_path.is_file().then(|| read_jsonl_lines(full_path));
                }
                if let Some(full) = full_lines
                    .as_ref()
                    .and_then(|lines| lines.get(idx))
                    .and_then(|line| parse_json_line(line))
                {
                    step = full;
                }
            }
        }

        let timestamp = parse_timestamp_ms(step.get("created_at"));
        if let Some(ts) = timestamp {
            first_timestamp_ms = Some(first_timestamp_ms.map_or(ts, |current| current.min(ts)));
            last_timestamp_ms = Some(last_timestamp_ms.map_or(ts, |current| current.max(ts)));
        }

        let step_type = step.get("type").and_then(Value::as_str).unwrap_or("");
        let step_index = step
            .get("step_index")
            .and_then(Value::as_u64)
            .unwrap_or(idx as u64);
        let entry_id = format!("agy-step-{step_index}");
        let timestamp_ms = timestamp.unwrap_or(0);

        match step_type {
            "USER_INPUT" => {
                let raw_content = step.get("content").and_then(Value::as_str).unwrap_or("");
                let cleaned = clean_antigravity_user_input(raw_content);
                if cleaned.is_empty() || is_injected_magic_context(raw_content, &cleaned) {
                    continue;
                }
                if title.is_none() {
                    title = Some(normalize_preview(&cleaned, 80));
                }
                message_count = message_count.saturating_add(1);
                messages.push(AntigravityMessage {
                    entry_id,
                    timestamp_ms,
                    role: "user".to_string(),
                    text_preview: normalize_preview(&cleaned, 500),
                    raw_json: step,
                });
            }
            "PLANNER_RESPONSE" => {
                let input_tokens = read_token(&step, "input_tokens");
                let cache_read_tokens = read_token(&step, "cache_read_tokens");
                let output_tokens = read_token(&step, "output_tokens");
                let has_tokens = input_tokens.is_some()
                    || cache_read_tokens.is_some()
                    || output_tokens.is_some();
                let input = input_tokens.unwrap_or(0);
                let cache_read = cache_read_tokens.unwrap_or(0);
                let output = output_tokens.unwrap_or(0);
                let total = read_token(&step, "total_tokens")
                    .unwrap_or(0)
                    .max(input.saturating_add(output).saturating_add(cache_read));
                let model = step
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                let created_at = step
                    .get("created_at")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let tool_calls = step.get("tool_calls").and_then(Value::as_array);
                let has_tool_calls = tool_calls.is_some_and(|calls| !calls.is_empty());
                let finish = if has_tool_calls {
                    Some("tool-calls".to_string())
                } else {
                    step.get("status")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                };

                if has_tokens {
                    let meaningful = input > 0 || cache_read > 0 || output > 0 || total > 0;
                    if meaningful {
                        has_usage_event = true;
                    }
                    cache_events.push(AntigravityCacheEvent {
                        message_id: entry_id.clone(),
                        timestamp_ms,
                        created_at,
                        input_tokens: input,
                        cache_read_tokens: cache_read,
                        output_tokens: output,
                        total_tokens: total,
                        model: model.clone(),
                        finish: finish.clone(),
                    });
                }

                let response_text = step
                    .get("response")
                    .and_then(Value::as_str)
                    .or_else(|| step.get("content").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let fallback_text = if response_text.is_empty() {
                    tool_calls
                        .map(|calls| {
                            calls
                                .iter()
                                .filter_map(|call| {
                                    call.get("name").and_then(Value::as_str).map(str::to_string)
                                })
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let preview = normalize_preview(
                    if !response_text.is_empty() {
                        &response_text
                    } else {
                        &fallback_text
                    },
                    500,
                );
                if !preview.is_empty() || has_tokens {
                    message_count = message_count.saturating_add(1);
                    messages.push(AntigravityMessage {
                        entry_id,
                        timestamp_ms,
                        role: "assistant".to_string(),
                        text_preview: preview,
                        raw_json: step,
                    });
                }
            }
            _ => {}
        }
    }

    ParsedTranscript {
        title: title.unwrap_or_else(|| "(no messages)".to_string()),
        message_count,
        has_usage_event,
        first_timestamp_ms,
        last_timestamp_ms,
        messages,
        cache_events,
    }
}

fn read_token(step: &Value, key: &str) -> Option<i64> {
    match step.get(key)? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().map(|v| v as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn meta_from_transcript(
    path: &Path,
    session_id: String,
    stamp: FileStamp,
) -> AntigravitySessionMeta {
    let parsed = parse_transcript(path);
    let file_mtime_ms = system_time_ms(stamp.modified);
    AntigravitySessionMeta {
        session_id,
        transcript_path: path.to_path_buf(),
        cwd: String::new(),
        created_at_ms: parsed.first_timestamp_ms.unwrap_or(file_mtime_ms),
        updated_at_ms: parsed.last_timestamp_ms.unwrap_or(file_mtime_ms),
        title: parsed.title,
        message_count: parsed.message_count,
        has_usage_event: parsed.has_usage_event,
    }
}

fn session_id_from_transcript_path(path: &Path) -> Option<String> {
    path.parent()?
        .parent()?
        .parent()?
        .file_name()?
        .to_str()
        .map(str::to_string)
}

pub fn read_antigravity_session_meta(path: &Path) -> Option<AntigravitySessionMeta> {
    let stamp = file_stamp(path)?;
    let cached = meta_cache()
        .read()
        .ok()
        .and_then(|cache| cache.get(path).cloned());
    if let Some((cached_stamp, cached)) = cached {
        if cached_stamp == stamp {
            return Some((*cached).clone());
        }
    }
    let session_id = session_id_from_transcript_path(path)?;
    let meta = Arc::new(meta_from_transcript(path, session_id, stamp));
    if let Ok(mut cache) = meta_cache().write() {
        cache.insert(path.to_path_buf(), (stamp, Arc::clone(&meta)));
    }
    Some((*meta).clone())
}

pub fn read_antigravity_session_detail(path: &Path) -> Option<Arc<AntigravitySessionDetail>> {
    let stamp = file_stamp(path)?;
    let cached = detail_cache()
        .read()
        .ok()
        .and_then(|cache| cache.get(path).cloned());
    if let Some((cached_stamp, cached)) = cached {
        if cached_stamp == stamp {
            return Some(cached);
        }
    }
    let session_id = session_id_from_transcript_path(path)?;
    let parsed = parse_transcript(path);
    let file_mtime_ms = system_time_ms(stamp.modified);
    let detail = Arc::new(AntigravitySessionDetail {
        meta: AntigravitySessionMeta {
            session_id,
            transcript_path: path.to_path_buf(),
            cwd: String::new(),
            created_at_ms: parsed.first_timestamp_ms.unwrap_or(file_mtime_ms),
            updated_at_ms: parsed.last_timestamp_ms.unwrap_or(file_mtime_ms),
            title: parsed.title,
            message_count: parsed.message_count,
            has_usage_event: parsed.has_usage_event,
        },
        messages: parsed.messages,
        cache_events: parsed.cache_events,
    });
    if let Ok(mut cache) = detail_cache().write() {
        if !cache.contains_key(path) && cache.len() >= MAX_CACHED_DETAILS {
            if let Some(oldest) = cache.keys().next().cloned() {
                cache.remove(&oldest);
            }
        }
        cache.insert(path.to_path_buf(), (stamp, Arc::clone(&detail)));
    }
    Some(detail)
}

pub fn scan_antigravity_brain_dir(root: &Path) -> Vec<AntigravitySessionMeta> {
    if !root.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut metas = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let transcript = entry
            .path()
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if !transcript.is_file() {
            continue;
        }
        if let Some(meta) = read_antigravity_session_meta(&transcript) {
            metas.push(meta);
        }
    }
    metas.sort_by_key(|meta| std::cmp::Reverse(meta.updated_at_ms));
    metas
}

fn deduplicate_sessions(
    mut sessions: Vec<(usize, AntigravitySessionMeta)>,
) -> Vec<AntigravitySessionMeta> {
    sessions.sort_by(|(left_priority, left), (right_priority, right)| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| left_priority.cmp(right_priority))
            .then_with(|| left.transcript_path.cmp(&right.transcript_path))
    });
    let mut seen = HashSet::new();
    sessions.retain(|(_, meta)| seen.insert(meta.session_id.clone()));
    sessions.into_iter().map(|(_, meta)| meta).collect()
}

pub fn scan_antigravity_session_dir() -> Vec<AntigravitySessionMeta> {
    deduplicate_sessions(
        antigravity_brain_roots()
            .into_iter()
            .enumerate()
            .flat_map(|(priority, root)| {
                scan_antigravity_brain_dir(&root)
                    .into_iter()
                    .map(move |meta| (priority, meta))
            })
            .collect(),
    )
}

pub fn scan_antigravity_cache_session_dir() -> Vec<AntigravitySessionMeta> {
    scan_antigravity_session_dir()
        .into_iter()
        .filter(|meta| meta.has_usage_event)
        .collect()
}

pub fn find_antigravity_session_path(session_id: &str) -> Option<PathBuf> {
    scan_antigravity_session_dir()
        .into_iter()
        .find(|meta| meta.session_id == session_id)
        .map(|meta| meta.transcript_path)
}

pub fn read_antigravity_messages(path: &Path) -> Vec<AntigravityMessage> {
    read_antigravity_session_detail(path)
        .map(|detail| detail.messages.clone())
        .unwrap_or_default()
}

pub fn read_antigravity_cache_events(path: &Path) -> Vec<AntigravityCacheEvent> {
    read_antigravity_session_detail(path)
        .map(|detail| detail.cache_events.clone())
        .unwrap_or_default()
}

pub fn read_antigravity_entry_times(path: &Path, message_ids: &[String]) -> HashMap<String, i64> {
    let wanted: HashSet<&str> = message_ids.iter().map(String::as_str).collect();
    if wanted.is_empty() {
        return HashMap::new();
    }
    let Some(detail) = read_antigravity_session_detail(path) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for message in &detail.messages {
        if wanted.contains(message.entry_id.as_str()) {
            out.insert(message.entry_id.clone(), message.timestamp_ms);
        }
    }
    out
}

#[cfg(test)]
pub fn clear_caches_for_tests() {
    if let Ok(mut cache) = meta_cache().write() {
        cache.clear();
    }
    if let Ok(mut cache) = detail_cache().write() {
        cache.clear();
    }
    if let Ok(mut roots) = test_roots().write() {
        *roots = None;
    }
}

#[cfg(test)]
pub fn set_test_root_for_tests(path: PathBuf) {
    if let Ok(mut roots) = test_roots().write() {
        *roots = Some(vec![path]);
    }
}

#[cfg(test)]
pub fn set_test_roots_for_tests(paths: Vec<PathBuf>) {
    if let Ok(mut roots) = test_roots().write() {
        *roots = Some(paths);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_transcript(root: &Path, conversation_id: &str, lines: &[&str]) -> PathBuf {
        let dir = root
            .join(conversation_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&dir).expect("create transcript dir");
        let path = dir.join("transcript.jsonl");
        fs::write(&path, lines.join("\n")).expect("write transcript");
        path
    }

    #[test]
    fn cleans_user_request_and_metadata_wrappers() {
        let raw = "<ADDITIONAL_METADATA>editor: vscode</ADDITIONAL_METADATA>\n<USER_REQUEST>\n  Explain the caching design  \n</USER_REQUEST>";
        assert_eq!(
            clean_antigravity_user_input(raw),
            "Explain the caching design"
        );

        let metadata_only =
            "  Keep the rules  \n<ADDITIONAL_METADATA>ignored</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>{}</USER_SETTINGS_CHANGE>";
        assert_eq!(
            clean_antigravity_user_input(metadata_only),
            "Keep the rules"
        );
        assert_eq!(
            clean_antigravity_user_input("  plain prompt \n"),
            "plain prompt"
        );
    }

    #[test]
    fn scan_parses_transcript_titles_tokens_and_skips_malformed_lines() {
        let temp = tempfile::tempdir().expect("tempdir");
        let transcript = write_transcript(
            temp.path(),
            "conv-123",
            &[
                r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-01-01T00:00:00.000Z","content":"<USER_REQUEST>Explain the architecture</USER_REQUEST><ADDITIONAL_METADATA>meta</ADDITIONAL_METADATA>"}"#,
                "{not valid json",
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-01-01T00:00:05.000Z","model":"gemini-4-carbon-low","response":"Uses SQLite FTS5 for search.","input_tokens":100,"cache_read_tokens":20,"output_tokens":12}"#,
                r#"{"step_index":2,"type":"USER_INPUT","created_at":"2026-01-01T00:00:06.000Z","content":"<USER_INPUT_CONTEXT><magic-context harness=\"antigravity\"><project-memory>- rule</project-memory></magic-context></USER_INPUT_CONTEXT>"}"#,
                r#"{"step_index":3,"type":"USER_INPUT","created_at":"2026-01-01T00:00:10.000Z","content":"<USER_REQUEST>How are embeddings cached?</USER_REQUEST>"}"#,
                r#"{"step_index":4,"type":"PLANNER_RESPONSE","created_at":"2026-01-01T00:00:15.000Z","model":"companion/ocgo-deepseek-v4.1-flash-low","response":"They live in the shared database.","input_tokens":140,"cache_read_tokens":25,"output_tokens":18}"#,
            ],
        );

        let metas = scan_antigravity_brain_dir(temp.path());
        assert_eq!(metas.len(), 1);
        let meta = &metas[0];
        assert_eq!(meta.session_id, "conv-123");
        assert_eq!(meta.title, "Explain the architecture");
        assert_eq!(meta.message_count, 4);
        assert!(meta.has_usage_event);
        assert_eq!(
            meta.created_at_ms,
            parse_timestamp_ms(Some(&Value::String("2026-01-01T00:00:00.000Z".to_string())))
                .unwrap()
        );
        assert_eq!(
            meta.updated_at_ms,
            parse_timestamp_ms(Some(&Value::String("2026-01-01T00:00:15.000Z".to_string())))
                .unwrap()
        );

        let messages = read_antigravity_messages(&transcript);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].text_preview, "Explain the architecture");
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].text_preview, "Uses SQLite FTS5 for search.");
        assert_eq!(messages[2].role, "user");
        assert_eq!(messages[2].text_preview, "How are embeddings cached?");
        assert_eq!(messages[3].role, "assistant");

        let events = read_antigravity_cache_events(&transcript);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].input_tokens, 100);
        assert_eq!(events[0].cache_read_tokens, 20);
        assert_eq!(events[0].output_tokens, 12);
        assert_eq!(events[0].model.as_deref(), Some("gemini-4-carbon-low"));
        assert_eq!(
            events[0].created_at.as_deref(),
            Some("2026-01-01T00:00:05.000Z")
        );
        assert_eq!(
            events[1].model.as_deref(),
            Some("companion/ocgo-deepseek-v4.1-flash-low")
        );
    }

    #[test]
    fn title_is_truncated_to_eighty_chars_and_falls_back_to_mtime_without_timestamps() {
        let temp = tempfile::tempdir().expect("tempdir");
        let long_title = "a".repeat(120);
        let line = format!(
            r#"{{"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>{long_title}</USER_REQUEST>"}}"#
        );
        let _ = write_transcript(temp.path(), "conv-long", &[&line]);
        let metas = scan_antigravity_brain_dir(temp.path());
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].title.chars().count(), 80);
        assert!(metas[0].created_at_ms > 0);
        assert_eq!(metas[0].created_at_ms, metas[0].updated_at_ms);
    }
}
