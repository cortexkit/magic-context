use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use crate::search::lab::{HistoryScope, Origin, Timeline};

use super::Spec;

pub(super) fn open(path: &Path) -> Result<Connection, String> {
    let path = path.to_str().ok_or("store path must be UTF-8")?;
    // An immutable SQLite backup needs no writable sidecars. Refuse a loose
    // copy with a write-ahead log rather than silently missing its rows.
    if Path::new(&format!("{path}-wal")).symlink_metadata().is_ok() {
        return Err("store has a WAL sidecar; supply a standalone SQLite backup".into());
    }
    let escaped = path
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    let conn = Connection::open_with_flags(
        format!("file:{escaped}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|e| format!("opening the frozen store read-only: {e}"))?;
    let version = crate::context_db::live_schema_version(&conn)
        .map_err(|e| format!("frozen store schema: {e}"))?;
    if version != i64::from(crate::context_db::SCHEMA_VERSION) {
        return Err(format!(
            "frozen store schema is {version}; this build reads {}",
            crate::context_db::SCHEMA_VERSION
        ));
    }
    Ok(conn)
}

pub(super) struct Memories {
    pub text: String,
    pub origins: BTreeMap<i64, (String, Origin)>,
    pub created: BTreeMap<i64, i64>,
    pub origins_outside_scope: usize,
}

#[derive(Default)]
pub(super) struct Related(BTreeMap<i64, RelatedMemory>);

struct RelatedMemory {
    category: String,
    created: i64,
    content: String,
    workspace: bool,
}

impl Related {
    pub(super) fn load(spec: &Spec, deadline: Instant) -> Result<Self, String> {
        if spec.related.values().all(Vec::is_empty)
            && spec
                .twins
                .as_ref()
                .is_none_or(|twins| twins.values().all(Vec::is_empty))
            && spec
                .newer
                .as_ref()
                .is_none_or(|newer| newer.values().all(Vec::is_empty))
        {
            return Ok(Self::default());
        }
        let mut conn = open(&spec.store)?;
        search_with_limit(
            &mut conn,
            deadline.saturating_duration_since(Instant::now()),
            super::VALIDATION_TIMEOUT,
            |conn| {
                let mut entries = BTreeMap::new();
                let mut memory = conn.prepare(
                "SELECT level, owner_id, category, created_at, content FROM memories WHERE id = ?1",
            ).map_err(|e| format!("reading related memories: {e}"))?;
                for (id, kind) in spec
                    .related
                    .values()
                    .flatten()
                    .map(|id| (*id, "related"))
                    .chain(
                        spec.twins
                            .iter()
                            .flat_map(|twins| twins.values().flatten())
                            .map(|id| (*id, "twin")),
                    )
                    .chain(
                        spec.newer
                            .iter()
                            .flat_map(|newer| newer.values().flatten())
                            .map(|id| (*id, "newer")),
                    )
                {
                    let std::collections::btree_map::Entry::Vacant(entry) = entries.entry(id)
                    else {
                        continue;
                    };
                    let row = memory
                        .query_row([id], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                RelatedMemory {
                                    category: row.get(2)?,
                                    created: row.get(3)?,
                                    content: row.get(4)?,
                                    workspace: false,
                                },
                            ))
                        })
                        .optional()
                        .map_err(|e| format!("reading related memory {id}: {e}"))?;
                    let missing = || {
                        format!("{kind} memory {id} does not exist in the frozen store for project {:?} or its workspace", spec.project)
                    };
                    let (level, owner, mut memory) = row.ok_or_else(missing)?;
                    match level.as_str() {
                        "project" if owner == spec.project => {}
                        "workspace" => {
                            let workspace = spec.workspace.as_deref().ok_or_else(|| {
                                format!("{kind} memory {id} is at workspace level, but the spec names no workspace")
                            })?;
                            if owner != workspace {
                                return Err(format!(
                                    "{kind} memory {id} belongs to workspace {owner:?}, not the spec's workspace {workspace:?}"
                                ));
                            }
                            memory.workspace = true;
                        }
                        _ => return Err(missing()),
                    }
                    entry.insert(memory);
                }
                let related = Self(entries);
                related.validate_newer_dates(conn, spec)?;
                Ok(related)
            },
        )
    }

    fn validate_newer_dates(&self, conn: &Connection, spec: &Spec) -> Result<(), String> {
        let Some(newer) = &spec.newer else {
            return Ok(());
        };
        let mut created_at = conn
            .prepare("SELECT created_at FROM memories WHERE id = ?1 AND level = 'project' AND owner_id = ?2")
            .map_err(|e| format!("reading judged memory creation times: {e}"))?;
        for (parent, ids) in newer.iter().filter(|(_, ids)| !ids.is_empty()) {
            let created = created_at
                .query_row(params![parent, spec.project], |row| row.get::<_, i64>(0))
                .optional()
                .map_err(|e| format!("reading creation time for memory {parent}: {e}"))?
                .ok_or_else(|| {
                    format!(
                        "newer: the frozen store contains no memory {parent} of project {:?}",
                        spec.project
                    )
                })?;
            for id in ids {
                if self.0[id].created <= created {
                    return Err(format!(
                        "newer: memory {id} must be newer than memory {parent}"
                    ));
                }
            }
        }
        Ok(())
    }

    fn render(
        &self,
        text: &mut String,
        judged: i64,
        ids: &[i64],
        first_shown: &mut BTreeMap<i64, i64>,
    ) {
        if ids.is_empty() {
            return;
        }
        writeln!(text, "Related memories outside your set:").expect("a string is writable");
        for id in ids {
            if let Some(parent) = first_shown.get(id) {
                writeln!(text, "#{id} (shown under memory {parent})")
                    .expect("a string is writable");
            } else {
                first_shown.insert(*id, judged);
                let RelatedMemory {
                    category,
                    created,
                    content,
                    workspace: _,
                } = &self.0[id];
                let day = chrono::DateTime::from_timestamp_millis(*created)
                    .map_or_else(|| created.to_string(), |dt| dt.date_naive().to_string());
                writeln!(text, "#{id} {category} ({day}): {content}")
                    .expect("a string is writable");
            }
        }
        text.push('\n');
    }

    fn render_twins(&self, text: &mut String, ids: &[i64], set: &BTreeSet<i64>) {
        if ids.is_empty() {
            return;
        }
        writeln!(text, "Written at the same moment from the same work:")
            .expect("a string is writable");
        for id in ids {
            Self::write_full(text, *id, &self.0[id], set.contains(id), false);
        }
        text.push('\n');
    }

    fn render_dated_list(
        &self,
        text: &mut String,
        heading: &str,
        parent: i64,
        ids: &[i64],
        set: &BTreeSet<i64>,
        first_shown: &mut BTreeMap<i64, i64>,
    ) {
        if ids.is_empty() {
            return;
        }
        writeln!(text, "{heading}").expect("a string is writable");
        for id in ids {
            let in_set = set.contains(id);
            // A pointer to a set memory's own entry would hide the text this
            // memory needs for comparison. Only outside memories get pointers.
            if !in_set {
                if let Some(first_parent) = first_shown.get(id) {
                    writeln!(text, "#{id} (shown under memory {first_parent})")
                        .expect("a string is writable");
                    continue;
                }
                first_shown.insert(*id, parent);
            }
            Self::write_full(text, *id, &self.0[id], in_set, true);
        }
        text.push('\n');
    }

    fn write_full(text: &mut String, id: i64, memory: &RelatedMemory, in_set: bool, dated: bool) {
        write!(text, "#{id} ").expect("a string is writable");
        if in_set {
            text.push_str("(in your set) ");
        } else if memory.workspace {
            text.push_str("(workspace) ");
        }
        if dated {
            let created = memory.created;
            let day = chrono::DateTime::from_timestamp_millis(created)
                .map_or_else(|| created.to_string(), |dt| dt.date_naive().to_string());
            writeln!(text, "{} ({day}): {}", memory.category, memory.content)
                .expect("a string is writable");
        } else {
            writeln!(text, "{}: {}", memory.category, memory.content)
                .expect("a string is writable");
        }
    }
}

pub(super) fn memories(
    conn: &Connection,
    spec: &Spec,
    scope: &HistoryScope,
    related: &Related,
    reasons: Option<&super::second_look::Reasons<'_>>,
) -> Result<Memories, String> {
    let project = &spec.project;
    let mut memory = conn
        .prepare(
            "SELECT category, created_at, source_type, importance, verified_at, content,
                    source_session_id, source_ordinals_json, updated_at
           FROM memories WHERE id = ?1 AND level = 'project' AND owner_id = ?2",
        )
        .map_err(|e| format!("reading frozen memories: {e}"))?;
    let mut links = conn.prepare(
        "SELECT DISTINCT file_path FROM memory_verifications WHERE memory_id = ?1 ORDER BY file_path",
    ).map_err(|e| format!("reading frozen file links: {e}"))?;
    let mut text = String::new();
    let mut timelines = HashMap::new();
    let mut origins = BTreeMap::new();
    let mut creation_times = BTreeMap::new();
    let mut origins_outside_scope = 0;
    let mut first_shown = BTreeMap::new();
    let set = spec.memory_ids.iter().copied().collect::<BTreeSet<_>>();
    for &id in &spec.memory_ids {
        let row = memory
            .query_row(params![id, project], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, i64>(8)?,
                ))
            })
            .optional()
            .map_err(|e| format!("reading memory {id}: {e}"))?;
        let (category, created, writer, importance, confirmed, content, session, ordinals, updated) =
            row.ok_or_else(|| {
                format!("the frozen store contains no memory {id} of project {project:?}")
            })?;
        let files = links
            .query_map([id], |row| row.get::<_, String>(0))
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
            .map_err(|e| format!("reading files for memory {id}: {e}"))?;
        let writer = match writer.as_deref() {
            Some("historian") => "summarizer",
            Some(writer) => writer,
            None => "unknown",
        };
        creation_times.insert(id, created);
        let created_label = if created == 0 {
            format!("unknown (last changed {})", date(updated))
        } else {
            date(created)
        };
        writeln!(text, "### Memory {id}\nCategory: {category}\nCreated: {created_label}\nWriter: {writer}\nImportance: {}\nLast confirmed: {}\nLinked files: {}",
            importance.map_or_else(|| "unset".into(), |n| n.to_string()),
            confirmed.map_or_else(|| "none".into(), date),
            if files.is_empty() { "none".into() } else { files.join(", ") },
        ).expect("a string is writable");
        if let Some(session) = session {
            let timeline = match timelines.entry(session.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let timeline = Timeline::load(conn, project, entry.key())?;
                    entry.insert(timeline)
                }
            };
            let spans = ordinals
                .as_deref()
                .and_then(|json| serde_json::from_str::<Vec<(i64, i64)>>(json).ok())
                .unwrap_or_default();
            if let Some(origin) = timeline
                .as_ref()
                .and_then(|timeline| timeline.origin(&spans, created))
            {
                if scope.contains(&session) {
                    writeln!(text, "origin: {}", origin.label(scope, &session))
                        .expect("a string is writable");
                    origins.insert(id, (session, origin));
                } else {
                    origins_outside_scope += 1;
                }
            }
        }
        if let Some(reasons) = reasons {
            reasons.render_memory(&mut text, id);
        }
        writeln!(text, "\n{content}\n").expect("a string is writable");
        match &spec.twins {
            None => {
                if let Some(ids) = spec.related.get(&id) {
                    related.render(&mut text, id, ids, &mut first_shown);
                }
            }
            Some(twins) => {
                if let Some(ids) = twins.get(&id) {
                    related.render_twins(&mut text, ids, &set);
                }
                if let Some(ids) = spec.related.get(&id) {
                    related.render_dated_list(
                        &mut text,
                        "Related memories:",
                        id,
                        ids,
                        &set,
                        &mut first_shown,
                    );
                }
                if let Some(ids) = spec.newer.as_ref().and_then(|newer| newer.get(&id)) {
                    related.render_dated_list(
                        &mut text,
                        "Newer memories on the same subject:",
                        id,
                        ids,
                        &set,
                        &mut first_shown,
                    );
                }
            }
        }
    }
    Ok(Memories {
        text,
        origins,
        created: creation_times,
        origins_outside_scope,
    })
}

fn date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(|| ms.to_string(), |dt| dt.to_rfc3339())
}

pub(super) const SEARCH_LIMIT: Duration = Duration::from_secs(20);

pub(super) fn search_with_limit<T>(
    conn: &mut Connection,
    limit: Duration,
    timed_out: &str,
    work: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    if limit.is_zero() {
        return Err(timed_out.into());
    }
    let deadline = Instant::now() + limit;
    conn.progress_handler(1000, Some(move || Instant::now() >= deadline))
        .map_err(|error| error.to_string())?;
    let answer = work(conn);
    conn.progress_handler(0, None::<fn() -> bool>)
        .map_err(|error| error.to_string())?;
    // Some of the memory and history searches skip a failing database read.
    // A deadline is a tool error even if the interrupted search returned no hits.
    if Instant::now() >= deadline {
        Err(timed_out.into())
    } else {
        answer
    }
}

#[cfg(test)]
#[test]
fn lab_search_interrupts_sql_and_keeps_the_connection_usable() {
    let mut conn = Connection::open_in_memory().unwrap();
    let result = search_with_limit(
        &mut conn,
        std::time::Duration::from_millis(5),
        "memory_search timed out; narrow the query",
        |conn| {
            conn.query_row("WITH RECURSIVE n(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM n WHERE x<4000000) SELECT sum(x) FROM n", [], |row| row.get::<_, i64>(0)).map_err(|e| e.to_string())
        },
    );
    assert_eq!(
        result,
        Err("memory_search timed out; narrow the query".into())
    );
    let value = conn
        .query_row("SELECT 7", [], |row| row.get::<_, i64>(0))
        .unwrap();
    assert_eq!(value, 7);
}
