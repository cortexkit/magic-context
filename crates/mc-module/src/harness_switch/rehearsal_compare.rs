//! Compare SQLite values without exposing them. Ordinary moved rows are kept
//! as exact typed tuples; all other rows are streamed into per-table digests.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use rusqlite::{params, params_from_iter, types::ValueRef, Connection, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::fts::{self, Level};
use super::{read_db, Name, Pair, Result};
use crate::retire::{decide::known_tables, metadata, rows};

#[derive(Clone, Copy)]
enum Scope<'a> {
    Owner(&'a str, bool),
    Sql(&'a str),
    Metadata,
    Sequence,
    Segments,
    DocumentShadow,
    Postings(&'static str),
    Document(bool),
    SummaryDocument,
    SummaryIndexConfig,
    Schema,
    UserVersion,
    Untouched,
}

/// A new table is not implicitly untouched: it needs an inventory entry
/// before a rehearsal can claim it compared the whole schema.
fn scope<'a>(store: &str, table: &str, columns: &BTreeSet<&'a str>) -> Result<Scope<'a>> {
    use Scope::*;
    Ok(match (store, table) {
        (_, "sqlite_stat1" | "sqlite_stat4") => Untouched,
        ("context", "schema_migrations_meta") => Metadata,
        ("context", "sqlite_sequence") => Sequence,
        ("context", "message_history_fts_data" | "message_history_fts_idx") => Segments,
        ("context", "message_history_fts_content" | "message_history_fts_docsize") => DocumentShadow,
        ("context", "compartments_fts_docsize") => Sql(
            "t.id IN (SELECT id FROM compartments WHERE (harness,session_id) IN ((?1,?2),(?3,?4)))",
        ),
        ("context", "compartments_fts_config") => SummaryIndexConfig,
        ("context", "memory_pending_facts" | "memory_activity_ledger") =>
            Sql("t.publication_id IN (SELECT publication_id FROM memory_publications WHERE source_session_id IN (?2,?4))"),
        ("context", "memory_fact_block_links") => Sql(
            "t.block_id IN (SELECT id FROM memory_fact_blocks WHERE source_session_id IN (?2,?4))
               OR t.fact_id IN (SELECT p.id FROM memory_pending_facts p JOIN memory_publications m USING(publication_id) WHERE m.source_session_id IN (?2,?4))"),
        // A memory can cite the chat being moved without belonging to it:
        // a global memory has no source session, but its provenance can name
        // the chat's session. Provenance can be a JSON array or a string
        // containing that array.
        ("context", "memories") => Sql(
            "t.source_session_id IN (?2,?4) OR EXISTS (
                SELECT 1
                FROM (SELECT CASE WHEN json_valid(t.metadata_json) THEN
                    json_extract(t.metadata_json, '$.source_candidate_provenance')
                END AS entries)
                JOIN json_each(CASE WHEN json_valid(entries) THEN
                    CASE WHEN json_type(entries) = 'array' THEN entries END
                END) AS citation
                WHERE CASE WHEN citation.type = 'object' THEN
                    json_extract(citation.value, '$.session_id') IN (?2,?4)
                END
            )"),
        ("context", "rescore_items") => Owner("target_session_id", false),
        ("sessions", "state_texts") => Sql(
            "t.id IN (SELECT id FROM state_text_refs WHERE (harness,session) IN ((?1,?2),(?3,?4)))
             AND t.id NOT IN (SELECT id FROM state_text_refs WHERE (harness,session) NOT IN ((?1,?2),(?3,?4)))"),
        (_, _) if columns.contains("session_id") => Owner("session_id", columns.contains("harness")),
        (_, _) if columns.contains("source_session_id") => Owner("source_session_id", columns.contains("harness")),
        (_, _) if columns.contains("session") => Owner("session", columns.contains("harness")),
        (_, _) if !columns.is_empty() => Untouched,
        _ => return Err(format!("unclassified table {store}.{table}").into()),
    })
}

fn tables(
    conn: &Connection,
    store: &str,
    level: Level,
) -> Result<BTreeMap<String, Scope<'static>>> {
    let known = known_tables(store);
    let fts = fts::inventory(conn, store)?;
    let mut statement =
        conn.prepare("SELECT name FROM main.sqlite_schema WHERE type='table' ORDER BY name")?;
    let found = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut inventory = BTreeMap::new();
    for table in found {
        let table = table?;
        let empty = BTreeSet::new();
        let rule = if fts.contains_key(table.as_str()) {
            if table == "compartments_fts" {
                Scope::SummaryDocument
            } else {
                Scope::Document(table == "message_history_fts")
            }
        } else if fts
            .keys()
            .any(|name| table == format!("{name}_idx") || table == format!("{name}_data"))
        {
            Scope::Segments
        } else {
            scope(store, &table, known.get(table.as_str()).unwrap_or(&empty))?
        };
        inventory.insert(table, rule);
    }
    for (table, kind) in fts {
        if kind.postings(level) {
            inventory.insert(format!("{table}_postings"), Scope::Postings(table));
        }
    }
    Ok(inventory)
}

pub(super) fn classify(pair: &Pair) -> Result<()> {
    for (name, path) in [("context", &pair.context), ("sessions", &pair.sessions)] {
        tables(&read_db(path)?, name, Level::Postings)?;
    }
    Ok(())
}

/// Hash typed, length-delimited rows, adding their SHA-256 values modulo
/// 2^256 with a count. Addition preserves multiplicity without tying the
/// digest to query order, physical rowids, or loading 13 GB into memory.
#[derive(Default, Debug, Eq, PartialEq)]
struct Multiset {
    sum: [u8; 32],
    count: u64,
}

impl Multiset {
    fn add(&mut self, hash: [u8; 32]) {
        self.count += 1;
        let mut carry = 0;
        for (total, byte) in self.sum.iter_mut().zip(hash) {
            let next = u16::from(*total) + u16::from(byte) + carry;
            *total = next as u8;
            carry = next >> 8;
        }
    }

    fn without(&self, excluded: &Self) -> Self {
        let mut sum = [0; 32];
        let mut borrow = 0;
        for ((out, total), excluded) in sum.iter_mut().zip(self.sum).zip(excluded.sum) {
            let next = i16::from(total) - i16::from(excluded) - borrow;
            *out = next as u8;
            borrow = i16::from(next < 0);
        }
        Self {
            sum,
            count: self.count - excluded.count,
        }
    }
}

#[derive(Default)]
struct Rows {
    moved: Vec<Box<[u8]>>,
    moved_postings: Multiset,
    excluded: Multiset,
}

#[derive(Default)]
struct Table {
    all: Multiset,
    startup_rows: Multiset,
    cases: Vec<Rows>,
}

#[derive(Clone, Default, Serialize)]
pub(super) struct Group {
    pub rows: u64,
    pub bytes: u64,
}

#[derive(Clone, Default, Serialize)]
pub(super) struct Audit {
    pub ms: f64,
    pub file_bytes: u64,
    pub ordinary: Group,
    pub documents: Group,
    pub postings: Group,
}

fn encode(
    row: &rusqlite::Row<'_>,
    start: usize,
    count: usize,
    bytes: &mut Vec<u8>,
) -> rusqlite::Result<()> {
    bytes.clear();
    for i in start..count {
        let (kind, body) = match row.get_ref(i)? {
            ValueRef::Null => (0, &[][..]),
            ValueRef::Integer(n) => {
                bytes.push(1);
                bytes.extend(n.to_le_bytes());
                continue;
            }
            ValueRef::Real(n) => {
                bytes.push(2);
                bytes.extend(n.to_bits().to_le_bytes());
                continue;
            }
            ValueRef::Text(s) => (3, s),
            ValueRef::Blob(b) => (4, b),
        };
        bytes.push(kind);
        bytes.extend((body.len() as u64).to_le_bytes());
        bytes.extend(body);
    }
    Ok(())
}

pub(super) struct Compared<'a> {
    pub source: &'a Name,
    pub target: &'a Name,
    pub service_record: bool,
    pub global_delta: bool,
    pub placeholder: bool,
}

struct Owners {
    keys: BTreeSet<String>,
    ranges: Vec<(String, String)>,
    service_key: String,
}

impl Owners {
    fn read(conn: &Connection, names: &Compared<'_>) -> Result<Self> {
        let mut keys = BTreeSet::new();
        let mut ranges = Vec::new();
        for name in [names.source, names.target] {
            keys.extend(metadata::session_keys(&name.session));
            keys.insert(rows::plan_key(&name.session));
            for family in metadata::move_families() {
                let key = format!("{family}{}:{}", name.harness, name.session);
                ranges.push(crate::move_batches::batch_bounds(&key));
                keys.insert(key);
            }
            ranges.extend([
                metadata::tag_owner_range(&name.session),
                metadata::index_skip_range(&name.session),
                metadata::outgoing_hold_range(&name.session),
            ]);
            let mut query =
                conn.prepare("SELECT id FROM compartments WHERE harness=?1 AND session_id=?2")?;
            for id in query.query_map(params![name.harness, name.session], |r| r.get(0))? {
                keys.extend(metadata::compartment_keys(id?));
            }
        }
        Ok(Self {
            keys,
            ranges,
            service_key: crate::harness_switch::record_key(
                &names.source.harness,
                &names.source.session,
            ),
        })
    }

    fn metadata(&self, key: &str) -> bool {
        self.keys.contains(key)
            || self
                .ranges
                .iter()
                .any(|(start, end)| (start.as_str()..end.as_str()).contains(&key))
    }
}

pub(super) struct Snapshot {
    tables: BTreeMap<String, Table>,
    pub audit: Audit,
}

impl Snapshot {
    /// One traversal for every selected comparison. Hash each row once,
    /// then add its hash to the total and the cases that exclude it. The
    /// input keeps only digests, not chat content; outputs keep moved rows.
    pub(super) fn read(
        pair: &Pair,
        level: Level,
        names: &[Compared<'_>],
        capture: bool,
        phase: &str,
    ) -> Result<Self> {
        Self::read_with_startup_rules(pair, level, names, capture, phase, None, None)
    }

    pub(super) fn read_with_startup_rules(
        pair: &Pair,
        level: Level,
        names: &[Compared<'_>],
        capture: bool,
        phase: &str,
        decision_cutoff: Option<u64>,
        reference_context: Option<&Connection>,
    ) -> Result<Self> {
        let started = Instant::now();
        let mut tick = ScanTick {
            phase,
            next: started + Duration::from_secs(60),
            rows: 0,
            bytes: 0,
        };
        let mut audit = Audit::default();
        let mut result = BTreeMap::new();
        for (name, path) in [("context", &pair.context), ("sessions", &pair.sessions)] {
            audit.file_bytes += std::fs::metadata(path)?.len();
            let file_connection;
            let conn = if let Some(conn) = reference_context.filter(|_| name == "context") {
                conn
            } else {
                file_connection = read_db(path)?;
                &file_connection
            };
            let owners = if name == "context" {
                names
                    .iter()
                    .map(|one| Owners::read(conn, one))
                    .collect::<Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            let mut scan = Scan {
                names,
                capture,
                owners,
                documents: BTreeMap::new(),
                summary_documents: BTreeMap::new(),
                decision_cutoff,
            };
            let mut inventory = tables(conn, name, level)?;
            inventory.extend([
                ("sqlite_schema".into(), Scope::Schema),
                ("user_version".into(), Scope::UserVersion),
            ]);
            for (table, rule) in inventory {
                if matches!(rule, Scope::Segments) {
                    continue;
                }
                let (group, meter) = match rule {
                    Scope::Postings(_) => ("postings", &mut audit.postings),
                    Scope::Document(_) | Scope::SummaryDocument => {
                        ("documents", &mut audit.documents)
                    }
                    _ => ("ordinary", &mut audit.ordinary),
                };
                let rows = scan.table(conn, &table, rule, meter, |bytes| tick.row(group, bytes))?;
                result.insert(format!("{name}.{table}"), rows);
            }
        }
        audit.ms = super::millis(started.elapsed());
        Ok(Self {
            tables: result,
            audit,
        })
    }

    pub(super) fn same_all(&self, other: &Self, level: Level) -> Result<()> {
        self.compare(other, level, "all rows", |_, a, b| a.all == b.all)
    }

    /// Compare every row of the startup prediction and result, except for
    /// expired view decisions and outgoing move holds. The audit checks
    /// those against the retention cutoff and move journal separately.
    pub(super) fn same_outside_startup(&self, other: &Self, level: Level) -> Result<()> {
        self.compare(
            other,
            level,
            "rows outside startup maintenance",
            |_, a, b| a.all.without(&a.startup_rows) == b.all.without(&b.startup_rows),
        )
    }

    pub(super) fn same_others(&self, case: usize, other: &Self, level: Level) -> Result<()> {
        self.compare(other, level, "other rows", |_, a, b| {
            a.all.without(&a.cases[case].excluded) == b.all.without(&b.cases[0].excluded)
        })
    }

    pub(super) fn same_moved(&self, other: &Self, level: Level) -> Result<()> {
        self.compare(other, level, "moved rows", |table, a, b| {
            // These derived rows are rebuilt as the summaries move. The
            // indexed chat term changes even if the body and rowid do not.
            if table.starts_with("context.compartments_fts") {
                return true;
            }
            let (a, b) = (&a.cases[0], &b.cases[0]);
            a.moved == b.moved && a.moved_postings == b.moved_postings
        })
    }

    fn compare(
        &self,
        other: &Self,
        level: Level,
        what: &str,
        same: impl Fn(&str, &Table, &Table) -> bool,
    ) -> Result<()> {
        fn wanted(table: &str, level: Level) -> bool {
            level == Level::Postings
                || !table.ends_with("_postings")
                || matches!(
                    table,
                    "context.memories_fts_postings" | "context.compartments_fts_postings"
                )
        }
        let keys = self.tables.keys().filter(|t| wanted(t, level));
        if keys
            .clone()
            .ne(other.tables.keys().filter(|t| wanted(t, level)))
        {
            return Err(format!("table inventory changed comparing {what}").into());
        }
        for table in keys {
            if !same(table, &self.tables[table], &other.tables[table]) {
                return Err(format!("{what} differ in {table}").into());
            }
        }
        Ok(())
    }
}

struct ScanTick<'a> {
    phase: &'a str,
    next: Instant,
    rows: u64,
    bytes: u64,
}

impl ScanTick<'_> {
    fn row(&mut self, group: &str, bytes: u64) {
        self.rows += 1;
        self.bytes += bytes;
        let now = Instant::now();
        if now >= self.next {
            println!(
                "scan progress phase={} group={} rows={} bytes={}",
                self.phase, group, self.rows, self.bytes
            );
            self.next = now + Duration::from_secs(60);
        }
    }
}

struct Scan<'a> {
    names: &'a [Compared<'a>],
    capture: bool,
    owners: Vec<Owners>,
    documents: BTreeMap<i64, Vec<usize>>,
    summary_documents: BTreeMap<i64, Vec<usize>>,
    decision_cutoff: Option<u64>,
}

impl Scan<'_> {
    fn table(
        &mut self,
        conn: &Connection,
        table: &str,
        rule: Scope<'_>,
        group: &mut Group,
        mut progress: impl FnMut(u64),
    ) -> Result<Table> {
        let predicate = match rule {
            Scope::Owner(column, true) => {
                Some(format!("(t.{column},t.harness) IN ((?2,?1),(?4,?3))"))
            }
            Scope::Owner(column, false) => Some(format!("t.{column} IN (?2,?4)")),
            Scope::Document(true) => Some("t.session_id IN (?2,?4)".into()),
            Scope::SummaryDocument => Some(
                "t.rowid IN (SELECT id FROM compartments WHERE (harness,session_id) IN ((?1,?2),(?3,?4)))".into(),
            ),
            Scope::Sql(sql) => Some(sql.to_owned()),
            _ => None,
        };
        let flags = predicate.as_ref().map(|_| self.names.len()).unwrap_or(0);
        let mut prefix = String::new();
        if let Some(predicate) = &predicate {
            for one in 0..flags {
                // Offset this expression's four parameters so each one
                // asks whether the row belongs to one particular move.
                let clause = predicate
                    .replace("?1", "{a}")
                    .replace("?2", "{b}")
                    .replace("?3", "{c}")
                    .replace("?4", "{d}")
                    .replace("{a}", &format!("?{}", one * 4 + 1))
                    .replace("{b}", &format!("?{}", one * 4 + 2))
                    .replace("{c}", &format!("?{}", one * 4 + 3))
                    .replace("{d}", &format!("?{}", one * 4 + 4));
                prefix.push_str(&clause);
                prefix.push(',');
            }
        }
        let q = crate::move_batches::quoted(table);
        let sql = match rule {
            Scope::Postings(base) => {
                conn.execute_batch(&format!(
                    "CREATE VIRTUAL TABLE temp.{q} USING fts5vocab(main,{base},instance)"
                ))?;
                format!("SELECT doc,col,term,offset FROM temp.{q}")
            }
            Scope::Schema => "SELECT type,name,tbl_name,sql FROM main.sqlite_schema".into(),
            Scope::UserVersion => "SELECT user_version FROM pragma_user_version".into(),
            // FTS5 advances its on-disk format the first time secure deletion
            // runs. The setting itself and all other index settings must match.
            Scope::SummaryIndexConfig => {
                format!("SELECT k, CASE WHEN k='version' AND v IN (4,5) THEN 5 ELSE v END FROM {q}")
            }
            Scope::Document(_) | Scope::SummaryDocument => {
                format!("SELECT {prefix}t.rowid,t.* FROM {q} t")
            }
            _ => format!("SELECT {prefix}t.* FROM {q} t"),
        };
        let mut statement = conn.prepare(&sql)?;
        let count = statement.column_count();
        let decision_at = if table == "view_decisions" && self.decision_cutoff.is_some() {
            Some(statement.column_index("at_ms")?)
        } else {
            None
        };
        let mut query = statement.query(params_from_iter(
            self.names.iter().take(flags).flat_map(|n| {
                [
                    &n.source.harness,
                    &n.source.session,
                    &n.target.harness,
                    &n.target.session,
                ]
            }),
        ))?;
        let mut result = Table {
            cases: (0..self.names.len()).map(|_| Rows::default()).collect(),
            ..Table::default()
        };
        let mut row_bytes = Vec::new();
        let mut chosen = Vec::new();
        while let Some(row) = query.next()? {
            chosen.clear();
            match rule {
                Scope::Metadata => {
                    let key = row.get_ref(0)?.as_str()?;
                    for (i, (names, owner)) in self.names.iter().zip(&self.owners).enumerate() {
                        if (names.service_record && key == owner.service_key)
                            || (names.global_delta && key == rows::PLAN_EPOCH_KEY)
                        {
                            chosen.push((i, false));
                        } else if owner.metadata(key) {
                            chosen.push((i, true));
                        }
                    }
                }
                Scope::Sequence
                    if matches!(
                        row.get_ref(0)?.as_str()?,
                        "session_meta_collection_revisions" | "compartments"
                    ) =>
                {
                    chosen.extend(
                        self.names
                            .iter()
                            .enumerate()
                            .filter(|(_, one)| one.global_delta)
                            .map(|(i, _)| (i, false)),
                    );
                }
                Scope::Postings("message_history_fts") | Scope::DocumentShadow => {
                    if let Some(indices) = self.documents.get(&row.get::<_, i64>(0)?) {
                        chosen.extend(indices.iter().copied().map(|i| (i, true)));
                    }
                }
                Scope::Postings("compartments_fts") => {
                    if let Some(indices) = self.summary_documents.get(&row.get::<_, i64>(0)?) {
                        chosen.extend(indices.iter().copied().map(|i| (i, true)));
                    }
                }
                _ => {
                    for i in 0..flags {
                        if row.get::<_, Option<bool>>(i)?.unwrap_or(false) {
                            chosen.push((i, true));
                        }
                    }
                    if matches!(rule, Scope::Document(true)) && !chosen.is_empty() {
                        self.documents
                            .insert(row.get(flags)?, chosen.iter().map(|&(i, _)| i).collect());
                    }
                    if matches!(rule, Scope::SummaryDocument) && !chosen.is_empty() {
                        self.summary_documents
                            .insert(row.get(flags)?, chosen.iter().map(|&(i, _)| i).collect());
                    }
                }
            }
            encode(row, flags, count, &mut row_bytes)?;
            group.rows += 1;
            group.bytes += row_bytes.len() as u64;
            progress(row_bytes.len() as u64);
            let hash = Sha256::digest(&row_bytes).into();
            result.all.add(hash);
            if let Some(cutoff) = self.decision_cutoff {
                let expected_touch = if let Some(at) = decision_at {
                    crate::store::read_unsigned::<u64>(row, at)? < cutoff
                } else if matches!(rule, Scope::Metadata) {
                    row.get_ref(0)?
                        .as_str()?
                        .starts_with(crate::agent_data::outgoing::PREFIX)
                } else {
                    false
                };
                if expected_touch {
                    result.startup_rows.add(hash);
                }
            }
            for &(i, moved) in &chosen {
                let case = &mut result.cases[i];
                case.excluded.add(hash);
                if self.capture && moved {
                    if matches!(rule, Scope::Postings(_)) {
                        case.moved_postings.add(hash);
                    } else {
                        case.moved.push(row_bytes.clone().into_boxed_slice());
                    }
                }
            }
        }
        for case in &mut result.cases {
            case.moved.sort_unstable();
        }
        Ok(result)
    }
}

/// A guarded move advances the retire epoch once on activation and once on
/// finalization, independently of its replay batch grouping.
pub(super) fn global_deltas(input: &Pair, output: &Pair, names: &Compared<'_>) -> Result<()> {
    let before = read_db(&input.context)?;
    let after = read_db(&output.context)?;
    let epoch = rows::plan_epoch(&before)?
        .checked_add(2)
        .ok_or("retire plan epoch overflow")?;
    let stored: String = after.query_row(
        "SELECT value FROM schema_migrations_meta WHERE key=?1",
        [rows::PLAN_EPOCH_KEY],
        |row| row.get(0),
    )?;
    if stored != epoch.to_string() {
        return Err("unexpected schema_migrations_meta.retire_plan_epoch delta".into());
    }
    sequence_delta(
        &before,
        &after,
        "compartments",
        i64::from(names.placeholder),
    )?;
    let chunks: i64 = before.query_row(
        "SELECT COUNT(*) FROM session_meta_chunks WHERE session_id=?1",
        [&names.source.session],
        |r| r.get(0),
    )?;
    // The chunk rekey trigger upserts both the old and new collection;
    // SQLite consumes an AUTOINCREMENT value even on the conflict branch.
    sequence_delta(
        &before,
        &after,
        "session_meta_collection_revisions",
        chunks.checked_mul(2).ok_or("chunk sequence overflow")?,
    )?;
    Ok(())
}

fn sequence_delta(before: &Connection, after: &Connection, table: &str, count: i64) -> Result<()> {
    let seq = |db: &Connection| {
        db.query_row(
            "SELECT seq FROM sqlite_sequence WHERE name=?1",
            [table],
            |r| r.get::<_, i64>(0),
        )
        .optional()
    };
    let prior = seq(before)?;
    let expected = if count == 0 {
        prior
    } else {
        let max: i64 = before.query_row(
            &format!(
                "SELECT COALESCE(MAX(id),0) FROM {}",
                crate::move_batches::quoted(table)
            ),
            [],
            |r| r.get(0),
        )?;
        Some(
            prior
                .unwrap_or(0)
                .max(max)
                .checked_add(count)
                .ok_or("sequence overflow")?,
        )
    };
    if expected != seq(after)? {
        return Err(format!("unexpected sqlite_sequence.{table} delta").into());
    }
    Ok(())
}
