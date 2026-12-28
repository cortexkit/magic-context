use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

pub(crate) use crate::search::lab::search_until;
use crate::search::lab::{HistoryScope, Origin, Timeline};

use super::spec::Finding;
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
    let (version, status) = crate::context_db::schema_compatibility(&conn)
        .map_err(|e| format!("frozen store schema: {e}"))?;
    if !status.can_serve() {
        return Err(format!(
            "frozen store schema is {version}; this build reads {}",
            crate::context_db::SCHEMA_VERSION
        ));
    }
    Ok(conn)
}

pub(crate) struct Memories {
    pub text: String,
    pub origins: BTreeMap<i64, (String, Origin)>,
    pub created: BTreeMap<i64, i64>,
    pub origins_outside_scope: usize,
}

#[derive(Default)]
pub(crate) struct Related(pub(crate) BTreeMap<i64, RelatedMemory>);

#[derive(Clone)]
pub(crate) struct RelatedMemory {
    pub(crate) category: String,
    pub(crate) created: i64,
    pub(crate) content: String,
    pub(crate) workspace: bool,
}

#[derive(Default)]
struct Shown {
    // Keep the original lists' pointers independent of findings, so that
    // adding a finding cannot change a different judged memory's lists.
    lists: BTreeMap<i64, i64>,
    findings: BTreeMap<i64, i64>,
    findings_under_parent: BTreeMap<i64, i64>,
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
            && spec
                .findings
                .as_ref()
                .is_none_or(|findings| findings.values().all(Vec::is_empty))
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
                    .findings
                    .iter()
                    .flat_map(|findings| findings.values().flatten())
                    .map(|finding| (finding.id, "findings"))
                    .chain(spec.related.values().flatten().map(|id| (*id, "related")))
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
                let memory = &self.0[id];
                write!(text, "#{id} ").expect("a string is writable");
                memory.write_body(text, true);
            }
        }
        text.push('\n');
    }

    fn render_findings(
        &self,
        text: &mut String,
        parent: i64,
        findings: &[Finding],
        set: &BTreeSet<i64>,
        shown: &mut Shown,
    ) {
        if findings.is_empty() {
            return;
        }
        writeln!(text, "What a first reader noticed:").expect("a string is writable");
        for finding in findings {
            let id = finding.id;
            let memory = &self.0[&id];
            text.push_str("- ");
            memory.write_label(text, id, set.contains(&id));
            let kind = finding.kind().expect("validated finding kind");
            write!(text, " ({}) {kind}", memory.day()).expect("a string is writable");
            let clause = unquote(finding.clause.trim()).trim();
            if !clause.is_empty() {
                text.push_str(": \"");
                for ch in super::facts::escape_line_breaks(clause).chars() {
                    if ch.is_control() || matches!(ch, '"' | '\u{2028}' | '\u{2029}') {
                        text.extend(ch.escape_debug());
                    } else {
                        text.push(ch);
                    }
                }
                text.push('"');
            }
            let first_parent = *shown.findings.entry(id).or_insert(parent);
            shown.findings_under_parent.insert(id, first_parent);
            if first_parent == parent {
                text.push_str("\n  ");
                memory.write_body(text, false);
            } else {
                write_pointer(text, first_parent);
            }
        }
        text.push('\n');
    }

    fn render_twins(&self, text: &mut String, ids: &[i64], set: &BTreeSet<i64>, shown: &Shown) {
        if ids.is_empty() {
            return;
        }
        writeln!(text, "Written at the same moment from the same work:")
            .expect("a string is writable");
        for id in ids {
            let memory = &self.0[id];
            memory.write_label(text, *id, set.contains(id));
            if let Some(first_parent) = shown.findings_under_parent.get(id) {
                write_pointer(text, *first_parent);
            } else {
                text.push(' ');
                memory.write_body(text, false);
            }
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
        shown: &mut Shown,
    ) {
        if ids.is_empty() {
            return;
        }
        writeln!(text, "{heading}").expect("a string is writable");
        for id in ids {
            let in_set = set.contains(id);
            // A pointer to a set memory's own entry would hide the text this
            // memory needs for comparison. Only outside memories get pointers.
            let previous_list = if in_set {
                None
            } else if let Some(first_parent) = shown.lists.get(id) {
                Some(*first_parent)
            } else {
                shown.lists.insert(*id, parent);
                None
            };
            let memory = &self.0[id];
            if let Some(first_parent) = shown.findings_under_parent.get(id) {
                memory.write_label(text, *id, in_set);
                write_pointer(text, *first_parent);
            } else if let Some(first_parent) = previous_list {
                write!(text, "#{id}").expect("a string is writable");
                write_pointer(text, first_parent);
            } else {
                memory.write_label(text, *id, in_set);
                text.push(' ');
                memory.write_body(text, true);
            }
        }
        text.push('\n');
    }
}

impl RelatedMemory {
    fn write_label(&self, text: &mut String, id: i64, in_set: bool) {
        write!(text, "#{id}").expect("a string is writable");
        if in_set {
            text.push_str(" (in your set)");
        } else if self.workspace {
            text.push_str(" (workspace)");
        }
    }

    fn day(&self) -> String {
        chrono::DateTime::from_timestamp_millis(self.created).map_or_else(
            || self.created.to_string(),
            |dt| dt.date_naive().to_string(),
        )
    }

    fn write_body(&self, text: &mut String, dated: bool) {
        text.push_str(&self.category);
        if dated {
            write!(text, " ({})", self.day()).expect("a string is writable");
        }
        writeln!(text, ": {}", self.content).expect("a string is writable");
    }
}

fn write_pointer(text: &mut String, parent: i64) {
    writeln!(text, " (shown under memory {parent})").expect("a string is writable");
}

fn unquote(text: &str) -> &str {
    let mut chars = text.chars();
    let (Some(open), Some(close)) = (chars.next(), chars.next_back()) else {
        return text;
    };
    if matches!(
        (open, close),
        ('"', '"')
            | ('\'', '\'')
            | ('`', '`')
            | ('＂', '＂')
            | ('＇', '＇')
            | ('“' | '‟', '”')
            | ('‘' | '‛', '’')
            | ('„', '“' | '”')
            | ('‚', '‘' | '’')
            | ('«', '»')
            | ('»', '«')
            | ('‹', '›')
            | ('›', '‹')
            | ('「', '」')
            | ('『', '』')
            | ('｢', '｣')
            | ('❛', '❜')
            | ('❝', '❞')
    ) {
        chars.as_str()
    } else {
        text
    }
}

pub(super) fn memories(
    conn: &Connection,
    spec: &Spec,
    scope: &HistoryScope,
    related: &Related,
    reasons: Option<&super::second_look::Reasons<'_>>,
) -> Result<Memories, String> {
    render_memories(
        conn,
        scope,
        related,
        MemoryBlocks {
            project: &spec.project,
            ids: &spec.memory_ids,
            related: &spec.related,
            twins: spec.twins.as_ref(),
            findings: spec.findings.as_ref(),
            newer: spec.newer.as_ref(),
            reasons,
            keeper_headers: None,
        },
    )
}

pub(crate) fn keeper_memories(
    conn: &Connection,
    scope: &HistoryScope,
    related: &Related,
    blocks: KeeperBlocks<'_>,
) -> Result<Memories, String> {
    render_memories(
        conn,
        scope,
        related,
        MemoryBlocks {
            project: blocks.project,
            ids: blocks.ids,
            related: blocks.related,
            twins: Some(blocks.twins),
            findings: None,
            newer: None,
            reasons: None,
            keeper_headers: Some(blocks.headers),
        },
    )
}

pub(crate) struct KeeperBlocks<'a> {
    pub(crate) project: &'a str,
    pub(crate) ids: &'a [i64],
    pub(crate) related: &'a BTreeMap<i64, Vec<i64>>,
    pub(crate) twins: &'a BTreeMap<i64, Vec<i64>>,
    pub(crate) headers: &'a BTreeMap<i64, String>,
}

struct MemoryBlocks<'a> {
    project: &'a str,
    ids: &'a [i64],
    related: &'a BTreeMap<i64, Vec<i64>>,
    twins: Option<&'a BTreeMap<i64, Vec<i64>>>,
    findings: Option<&'a BTreeMap<i64, Vec<Finding>>>,
    newer: Option<&'a BTreeMap<i64, Vec<i64>>>,
    reasons: Option<&'a super::second_look::Reasons<'a>>,
    keeper_headers: Option<&'a BTreeMap<i64, String>>,
}

fn render_memories(
    conn: &Connection,
    scope: &HistoryScope,
    related: &Related,
    blocks: MemoryBlocks<'_>,
) -> Result<Memories, String> {
    let project = blocks.project;
    let mut memory = conn
        .prepare(
            "SELECT category, created_at, source_type, importance, verified_at, content,
                    source_session_id, source_ordinals_json, updated_at
           FROM memories WHERE id = ?1 AND level = 'project' AND owner_id = ?2",
        )
        .map_err(|e| format!("reading frozen memories: {e}"))?;
    let mut links = blocks.keeper_headers.is_none().then(|| conn.prepare(
        "SELECT DISTINCT file_path FROM memory_verifications WHERE memory_id = ?1 ORDER BY file_path",
    )).transpose().map_err(|e| format!("reading frozen file links: {e}"))?;
    let mut text = String::new();
    let mut timelines = HashMap::new();
    let mut origins = BTreeMap::new();
    let mut creation_times = BTreeMap::new();
    let mut origins_outside_scope = 0;
    let mut shown = Shown::default();
    let set = blocks.ids.iter().copied().collect::<BTreeSet<_>>();
    for &id in blocks.ids {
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
        writeln!(text, "### Memory {id}\nCategory: {category}\nCreated: {created_label}\nWriter: {writer}\nImportance: {}\nLast confirmed: {}",
            importance.map_or_else(|| "unset".into(), |n| n.to_string()),
            confirmed.map_or_else(|| "none".into(), date),
        ).expect("a string is writable");
        if let Some(header) = blocks.keeper_headers.and_then(|headers| headers.get(&id)) {
            text.push_str(header);
        }
        if let Some(links) = &mut links {
            let files = links
                .query_map([id], |row| row.get::<_, String>(0))
                .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
                .map_err(|e| format!("reading files for memory {id}: {e}"))?;
            let files = if files.is_empty() {
                "none".into()
            } else {
                files.join(", ")
            };
            writeln!(text, "Linked files: {files}").expect("a string is writable");
        }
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
        if let Some(reasons) = blocks.reasons {
            reasons.render_memory(&mut text, id);
        }
        writeln!(text, "\n{content}\n").expect("a string is writable");
        match blocks.twins {
            None => {
                if let Some(ids) = blocks.related.get(&id) {
                    related.render(&mut text, id, ids, &mut shown.lists);
                }
            }
            Some(twins) => {
                shown.findings_under_parent.clear();
                if let Some(findings) = blocks.findings.and_then(|findings| findings.get(&id)) {
                    related.render_findings(&mut text, id, findings, &set, &mut shown);
                }
                if let Some(ids) = twins.get(&id) {
                    related.render_twins(&mut text, ids, &set, &shown);
                }
                if let Some(ids) = blocks.related.get(&id) {
                    related.render_dated_list(
                        &mut text,
                        "Related memories:",
                        id,
                        ids,
                        &set,
                        &mut shown,
                    );
                }
                if let Some(ids) = blocks.newer.and_then(|newer| newer.get(&id)) {
                    related.render_dated_list(
                        &mut text,
                        "Newer memories on the same subject:",
                        id,
                        ids,
                        &set,
                        &mut shown,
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

pub(crate) const SEARCH_LIMIT: Duration = Duration::from_secs(20);

pub(crate) fn search_with_limit<T>(
    conn: &mut Connection,
    limit: Duration,
    timed_out: &str,
    work: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    search_until(conn, Instant::now() + limit, timed_out, work)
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

#[cfg(test)]
#[test]
fn frozen_reader_accepts_ahead_store_only_with_a_readable_mark() {
    use crate::context_db::{ContextDb, SCHEMA_VERSION};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let db = ContextDb::create(&path).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, 'future', 0)",
            [SCHEMA_VERSION + 1],
        ).unwrap();
    });
    drop(db);
    assert!(open(&path).is_ok());
    let conn = Connection::open(&path).unwrap();
    conn.execute("DELETE FROM cortexkit_schema_needed", [])
        .unwrap();
    drop(conn);
    assert!(open(&path).err().unwrap().contains("frozen store schema"));
}
