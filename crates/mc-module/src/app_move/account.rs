//! Reconcile source rows independently of the copy code and its progress.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::legacy_projects::IMPORT_BATCH;

use super::listing::OLD_CHATS;
use super::state::{self, Move, Totals};
use super::units::{self, Ensure, Key, Unit};
use super::wire::{AccountRow, Left, Problem};

// Git commits are an index, not data: the module reads them from the repository
// itself as soon as a chat runs there.
const KINDS: [&str; 7] = [
    "chat",
    "summary",
    "memory",
    "note",
    "primer",
    "archived_memory",
    "dismissed_note",
];

struct Count {
    kind: &'static str,
    old: u64,
    brought: u64,
    left: u64,
}

struct Origin {
    project: String,
    owned: bool,
    present: bool,
    inherited: bool,
    comparison: Option<String>,
}

type Origins = HashMap<(String, String), Vec<Origin>>;
type Reasons = BTreeMap<(&'static str, String), u64>;

struct Account {
    counts: [Count; 7],
    reasons: Reasons,
    by_unit: BTreeMap<Key, Reasons>,
}

impl Account {
    fn new() -> Self {
        Self {
            counts: KINDS.map(|kind| Count {
                kind,
                old: 0,
                brought: 0,
                left: 0,
            }),
            reasons: BTreeMap::new(),
            by_unit: BTreeMap::new(),
        }
    }

    fn row(&mut self, kind: usize, count: u64, unit: Option<&Unit>, result: Result<bool, &str>) {
        let line = &mut self.counts[kind];
        line.old += count;
        match result {
            Ok(true) => line.brought += count,
            Ok(false) => (),
            Err(reason) => {
                line.left += count;
                *self
                    .reasons
                    .entry((line.kind, reason.to_owned()))
                    .or_default() += count;
                if let Some(unit) = unit {
                    *self
                        .by_unit
                        .entry(unit.key.clone())
                        .or_default()
                        .entry((line.kind, reason.to_owned()))
                        .or_default() += count;
                }
            }
        }
    }

    fn finish(self, totals: &mut Totals) -> Option<Problem> {
        totals.left = reasons(self.reasons);
        totals.account = self
            .counts
            .into_iter()
            .map(|row| AccountRow {
                kind: row.kind.to_owned(),
                old: row.old,
                brought: row.brought,
                left: row.left,
                unexplained: row.old as i64 - row.brought as i64 - row.left as i64,
            })
            .collect();
        let mut missing = totals.account.iter().filter(|row| row.unexplained != 0);
        let first = missing.next()?;
        let second = missing.next();
        let message = if first.unexplained == 1 && second.is_none() {
            let name = first.kind.replace('_', " ");
            format!("1 {name} was neither moved nor left behind for a known reason.")
        } else {
            let count = first.unexplained.abs()
                + second.map_or(0, |row| row.unexplained.abs())
                + missing.map(|row| row.unexplained.abs()).sum::<i64>();
            format!("The move could not reconcile the counts for {count} entries.")
        };
        Some(Refusal::new("account_open", &message, None).into())
    }
}

fn reasons(reasons: Reasons) -> Vec<Left> {
    reasons
        .into_iter()
        .map(|((kind, reason), count)| Left {
            kind: kind.into(),
            reason,
            count,
        })
        .collect()
}

fn origins(conn: &Connection, id: &str) -> rusqlite::Result<Origins> {
    let mut found = HashMap::<_, Vec<_>>::new();
    let mut statement = conn.prepare(
        "SELECT namespace,source_table,source_key,app_move_id IS ?1,
                coalesce(m.id,n.id,p.id) IS NOT NULL,
                json_extract(app_move_copy,'$.previous_move') IS NOT NULL,
                CASE WHEN json_extract(app_move_copy,'$.comparison[0]') IS ?1
                     THEN json_extract(app_move_copy,'$.comparison[1]') END
           FROM mc_import_origins o
           LEFT JOIN memories m ON o.source_table IN ('memories','user_memories') AND m.id=CAST(o.destination_key AS INTEGER)
           LEFT JOIN notes n ON o.source_table='notes' AND n.id=CAST(o.destination_key AS INTEGER)
           LEFT JOIN primers p ON o.source_table='primers' AND p.id=CAST(o.destination_key AS INTEGER)
          WHERE o.source_table IN ('memories','user_memories','notes','primers')",
    )?;
    let mut rows = statement.query([id])?;
    while let Some(row) = rows.next()? {
        found
            .entry((row.get(1)?, row.get(2)?))
            .or_default()
            .push(Origin {
                project: row.get(0)?,
                owned: row.get(3)?,
                present: row.get(4)?,
                inherited: row.get(5)?,
                comparison: row.get(6)?,
            });
    }
    Ok(found)
}

fn chat_result(unit: Option<&Unit>) -> Result<bool, &str> {
    let Some(unit) = unit else {
        return Ok(false);
    };
    if unit.state == "done" && unit.info.switched_target.is_some() {
        return Ok(true);
    }
    if let Some(reason) = &unit.reason {
        return Err(reason);
    }
    Ok(unit.state == "done" && unit.receipt.is_some())
}

fn project_result<'a>(
    unit: Option<&'a Unit>,
    origins: &'a [Origin],
    dest: &Connection,
    question: Option<&str>,
) -> rusqlite::Result<Result<bool, &'a str>> {
    let Some(unit) = unit else {
        return Ok(Ok(false));
    };
    if let Some(reason) = &unit.reason {
        return Ok(Err(reason));
    }
    let projects: Vec<&str> = if unit.key.kind == "person" {
        vec!["user"]
    } else {
        unit.info
            .folders
            .iter()
            .filter_map(|folder| match unit.targets.get(folder) {
                Some(Ensure::Project { project, .. }) => Some(project.as_str()),
                _ => None,
            })
            .collect()
    };
    if projects.is_empty() {
        return Ok(Ok(false));
    }
    let mut brought = false;
    let mut left = "already_there";
    for project in projects {
        match origins.iter().find(|origin| origin.project == project) {
            Some(origin) if origin.owned && !origin.present && !origin.inherited => {
                return Ok(Ok(false))
            }
            Some(origin) => {
                brought |= origin.present
                    && origin
                        .comparison
                        .as_deref()
                        .map_or(origin.owned, |result| result == "brought");
                if origin.comparison.as_deref() == Some("changed_in_both") {
                    left = "changed_in_both";
                } else if left != "changed_in_both"
                    && (origin.inherited || origin.comparison.as_deref() == Some("moved_before"))
                {
                    left = "moved_before";
                }
            }
            None => {
                let same_primer = if let Some(question) = question {
                    dest.prepare_cached(
                        "SELECT 1 FROM primers WHERE project_path=?1 AND question=?2 LIMIT 1",
                    )?
                    .query_row(params![project, question], |_| Ok(()))
                    .optional()?
                    .is_some()
                } else {
                    false
                };
                if !same_primer {
                    return Ok(Ok(false));
                }
            }
        }
    }
    Ok(if brought { Ok(true) } else { Err(left) })
}

fn chats(
    old: &Connection,
    dest: &Connection,
    units: &BTreeMap<Key, Unit>,
    account: &mut Account,
) -> rusqlite::Result<()> {
    for (kind, sql) in [(0, format!("SELECT app,session_id,1 FROM ({OLD_CHATS})")),
        (1, "SELECT CASE harness WHEN 'opencode' THEN 'opencode2' ELSE harness END AS app, session_id,count(*) FROM compartments GROUP BY app,session_id".into()),
        (3, "SELECT CASE harness WHEN 'opencode' THEN 'opencode2' ELSE harness END AS app, coalesce(session_id,''),count(*) FROM notes WHERE type='session' AND status<>'dismissed' GROUP BY app,session_id".into()),
        (6, "SELECT CASE harness WHEN 'opencode' THEN 'opencode2' ELSE harness END AS app, coalesce(session_id,''),count(*) FROM notes WHERE type='session' AND status='dismissed' GROUP BY app,session_id".into()),
    ] {
        let mut statement = old.prepare(&sql)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let unit = units.get(&Key::new("chat", row.get::<_, String>(0)?, row.get::<_, String>(1)?));
            let old = row.get::<_, i64>(2)? as u64;
            match (kind, unit, chat_result(unit)) {
                (0, _, result) | (_, _, result @ (Err(_) | Ok(false))) => account.row(kind, old, unit, result),
                (_, Some(unit), Ok(true)) if unit.info.switched_target.is_some() => {
                    // Used chats have a separate accounting read of what still
                    // matches; unrelated newer rows are not imported rows.
                }
                (_, Some(unit), Ok(true)) => {
                    let sql = match kind {
                        1 => "SELECT count(*) FROM compartments WHERE session_id=?1 AND harness=?2",
                        3 => "SELECT count(*) FROM notes WHERE session_id=?1 AND harness=?2 AND type='session' AND status<>'dismissed'",
                        6 => "SELECT count(*) FROM notes WHERE session_id=?1 AND harness=?2 AND type='session' AND status='dismissed'",
                        _ => unreachable!("only chat summaries and notes are counted here"),
                    };
                    let brought = dest.prepare_cached(sql)?.query_row(params![unit.target, unit.key.app], |r| r.get::<_, i64>(0))? as u64;
                    let left = unit.receipt.as_ref().filter(|_| kind == 1).map_or(0, |r| r.summaries_left_out);
                    if left > 0 {
                        account.row(kind, left, Some(unit), Err("not_in_chat"));
                    }
                    account.counts[kind].old = account.counts[kind].old - left + old;
                    account.counts[kind].brought += brought;
                }
                (_, None, Ok(true)) => unreachable!("brought chats have a unit"),
            }
        }
    }
    for unit in units.values() {
        if let Some(target) = &unit.info.switched_target {
            kept_chat_rows(old, dest, account, unit, target)?;
        }
    }
    Ok(())
}

fn kept_chat_rows(
    old: &Connection,
    dest: &Connection,
    account: &mut Account,
    unit: &Unit,
    target: &str,
) -> rusqlite::Result<()> {
    for (table, data, filter, kind) in [
        (
            "compartments",
            "json_array(created_at,title,content,p1,p2,p3,p4)",
            "1",
            "1",
        ),
        (
            "notes",
            "json_array(created_at,content)",
            "type='session'",
            "CASE WHEN status='dismissed' THEN 6 ELSE 3 END",
        ),
    ] {
        let query =
            format!("SELECT {data} FROM {table} WHERE session_id=?1 AND harness=?2 AND ({filter})");
        let mut dest_read = dest.prepare_cached(&query)?;
        let mut slots = HashMap::<String, u64>::new();
        for row in dest_read.query_map(params![target, unit.key.app], |r| r.get::<_, String>(0))? {
            *slots.entry(row?).or_default() += 1;
        }
        let mut source_read = old.prepare_cached(&format!(
            "SELECT {data},{kind} FROM {table} WHERE session_id=?1 AND
               (harness=?2 OR (?2='opencode2' AND harness='opencode')) AND ({filter}) ORDER BY id",
        ))?;
        let mut rows = source_read.query(params![unit.key.source, unit.key.app])?;
        while let Some(row) = rows.next()? {
            let data: String = row.get(0)?;
            let result = match slots.get_mut(&data) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    Ok(true)
                }
                Some(_) if table == "notes" => Err("already_there"),
                _ => Err("moved_before"),
            };
            account.row(row.get::<_, i64>(1)? as usize, 1, Some(unit), result);
        }
    }
    Ok(())
}

fn projects(
    old: &Connection,
    dest: &Connection,
    units: &BTreeMap<Key, Unit>,
    account: &mut Account,
    id: &str,
) -> rusqlite::Result<()> {
    let origins = origins(dest, id)?;
    // Start from independent, unfiltered identities. Missing rows in the
    // copier's source temp table cannot shrink these queries' answers.
    let mut statement = old.prepare(
        "SELECT 'memories',CAST(o.id AS TEXT),'project',CASE WHEN m.level='project' THEN m.owner_id END,
                CASE WHEN coalesce(o.status,'active') IN ('active','permanent')
                        AND (o.expires_at IS NULL OR o.expires_at>?1) THEN 2 ELSE 5 END, NULL
           FROM app_move_old_memories o LEFT JOIN memories m ON m.id=o.id
         UNION ALL SELECT 'user_memories',CAST(id AS TEXT),'person','',
               CASE WHEN status IN ('active','permanent') THEN 2 ELSE 5 END,NULL FROM app_move_old_user_memories
         UNION ALL SELECT 'notes',CAST(id AS TEXT),'project',coalesce(project_path,''),
               CASE WHEN status='dismissed' THEN 6 ELSE 3 END,NULL FROM notes WHERE type IS NOT 'session'
         UNION ALL SELECT 'primers',CAST(id AS TEXT),'project',project_path,4,question FROM primers",
    )?;
    let mut rows = statement.query([state::now()])?;
    while let Some(row) = rows.next()? {
        let table: String = row.get(0)?;
        let source_key: String = row.get(1)?;
        let kind = if row.get_ref(2)?.as_str()? == "person" {
            "person"
        } else {
            "project"
        };
        let unit = row
            .get::<_, Option<String>>(3)?
            .and_then(|source| units.get(&Key::new(kind, "", source)));
        let question: Option<String> = row.get(5)?;
        let existing = origins
            .get(&(table, source_key))
            .map(Vec::as_slice)
            .unwrap_or_default();
        account.row(
            row.get::<_, i64>(4)? as usize,
            1,
            unit,
            project_result(unit, existing, dest, question.as_deref())?,
        );
    }
    Ok(())
}

pub(super) fn check(old: &Connection, path: &Path, record: Move) -> rusqlite::Result<()> {
    let released = if record.totals.has_accounted() {
        Some(super::cleanup::release_missing(path, &record.id)?)
    } else {
        None
    };
    let mut reader = state::read(path)?;
    let tx = reader.transaction()?;
    let units = units::all(&tx, &record.id)?;
    let mut account = Account::new();
    chats(old, &tx, &units, &mut account)?;
    projects(old, &tx, &units, &mut account, &record.id)?;
    tx.commit()?;

    let mut conn = state::work_writer(path)?;
    let entries: Vec<_> = units
        .into_keys()
        .map(|key| {
            let left = reasons(account.by_unit.remove(&key).unwrap_or_default());
            (key, left)
        })
        .collect();
    for batch in entries.chunks(IMPORT_BATCH) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (key, left) in batch {
            tx.execute(
                "UPDATE app_move_units SET counts=json_set(counts,'$.left',json(?5))
                        WHERE move_id=?1 AND kind=?2 AND app=?3 AND source_key=?4",
                params![
                    record.id,
                    key.kind,
                    key.app,
                    key.source,
                    state::encode(left)?
                ],
            )?;
        }
        tx.commit()?;
    }
    let mut totals = record.totals;
    let problem = account.finish(&mut totals);
    totals.accounted = true;
    totals.checked_at_ms = (problem.is_none() && totals.clean_look).then(state::now);
    state::finish(
        path,
        &record.id,
        "checking",
        if problem.is_none() { "ready" } else { "failed" },
        &totals,
        problem,
    )?;
    if let Some(released) = released {
        tracing::info!(move_id=%record.id, released, "ck-mc: released missing app move copies");
    }
    Ok(())
}
