#[cfg(unix)]
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use cortexkit_doctor::{Evidence, EvidenceValue, Finding, Severity};
use rusqlite::{Connection, OptionalExtension};

use crate::agent_data::journal;
use crate::context_db;
use crate::replica::local_only_outbox_count;
pub(super) use crate::sqlite_checkpoint::immutable;
use crate::storage_paths::{CONTEXT_DB, SESSION_DB};
use mc_db::schema_compat::Compatibility;

use super::damage::{self, StoreDamage};
#[cfg(unix)]
use super::files::{child_dir, regular_file};
use super::files::{sidecar, DataDir, Sidecars};
use super::{code, count, evidence, finding, path_evidence, Budget, WIRE_MAX_INTEGER};

const HOUR_MS: i64 = 60 * 60 * 1000;

#[derive(Default)]
pub(super) struct StoreScan {
    timed_out: bool,
    lookup_failed: u64,
    journal_bytes: Option<u64>,
    damage_incomplete: Vec<Evidence>,
    pub(super) old_database_unreadable: bool,
}

impl StoreScan {
    pub(super) fn evidence(self) -> Vec<Evidence> {
        let mut details = self.damage_incomplete;
        if self.timed_out
            || self.lookup_failed > 0
            || self.journal_bytes.is_some()
            || !details.is_empty()
        {
            details.push(code("stores_phase", "stores"));
            if self.timed_out {
                details.push(evidence("stores_timed_out", EvidenceValue::Bool(true)));
            }
            if self.lookup_failed > 0 {
                details.push(count("stores_open_failed_count", self.lookup_failed));
            }
            if let Some(bytes) = self.journal_bytes {
                details.push(code("journal_reason", "journal_size_limit"));
                details.push(evidence(
                    "journal_bytes",
                    EvidenceValue::Bytes(bytes.min(WIRE_MAX_INTEGER)),
                ));
            }
        }
        details
    }

    fn expired(&mut self, budget: &Budget) -> bool {
        self.timed_out |= budget.expired();
        self.timed_out
    }
}

pub(super) fn check(
    data: &DataDir,
    unix_ms: i64,
    budget: &Budget,
    findings: &mut Vec<Finding>,
) -> StoreScan {
    check_with_open(data, unix_ms, budget, findings, immutable)
}

pub(super) fn check_with_open(
    data: &DataDir,
    unix_ms: i64,
    budget: &Budget,
    findings: &mut Vec<Finding>,
    open: impl FnOnce(&Path) -> rusqlite::Result<Connection>,
) -> StoreScan {
    let mut scan = StoreScan {
        old_database_unreadable: old_header_is_unreadable(data),
        ..StoreScan::default()
    };
    if scan.expired(budget) {
        return scan;
    }
    let mut sessions_unreadable = false;
    let mut context_unreadable = false;
    let mut in_use = Vec::new();
    let mut sessions_damage = StoreDamage::default();
    let mut context_damage = StoreDamage::default();
    let mut missing_plans = std::collections::BTreeSet::new();
    let sessions_header = header(data, SESSION_DB);
    let supported = crate::store::SCHEMA_VERSION;
    let inspect_sessions = matches!(&sessions_header, Ok(Some(found)) if *found >= supported)
        || (budget.is_full() && matches!(&sessions_header, Ok(Some(_))));
    match sessions_header {
        Err(error) if super::files::is_link_error(&error) => scan.lookup_failed += 1,
        Err(_) => sessions_unreadable = true,
        _ => (),
    }
    let mut sessions_unknown = Vec::new();
    let mut has_chats = false;
    if !scan.expired(budget) {
        let mut sessions = data.sidecars(SESSION_DB);
        if inspect_sessions
            && !read_closed_store(
                data,
                SESSION_DB,
                &mut sessions,
                budget,
                &mut scan,
                immutable,
                |mut conn| {
                    let found: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
                    let status = crate::store::serving_compatibility(&conn, found)?;
                    match status {
                        Compatibility::AheadUsable => findings.push(ahead_usable(
                            "store.sessions.ahead_usable",
                            i64::from(found),
                            supported,
                        )),
                        Compatibility::TooNew => findings.push(finding(
                            "store.sessions.too_new",
                            Severity::Error,
                            "The session-state store is newer than this version of Magic Context can read. Run `ck upgrade` to install the newest release.",
                            versions(i64::from(found), "supported_version", i64::from(supported)),
                        )),
                        _ => (),
                    }
                    has_chats = conn
                        .query_row("SELECT EXISTS (SELECT 1 FROM sessions)", [], |row| {
                            row.get(0)
                        })
                        .unwrap_or(false);
                    let normal = if status.can_serve() {
                        // Name unrecognized session tables that prevent cleanup of retired chats.
                        sessions_unknown =
                            crate::retire::decide::unknown_tables_in(&conn, "sessions")
                                .unwrap_or_default();
                        super::packs::read(&conn, budget, findings)
                    } else {
                        Ok(())
                    };
                    sessions_damage.after_read(&mut conn, budget, normal)
                },
            )
        {
            sessions_unreadable = true;
        }
        sidecar_evidence(
            data,
            SESSION_DB,
            "sessions",
            &sessions,
            &mut in_use,
            &mut scan,
        );
        if sessions.present.contains(&"wal") {
            in_use.push(evidence(
                "sessions_version_may_be_stale",
                EvidenceValue::Bool(true),
            ));
        }
        if !scan.expired(budget) {
            // A write-ahead log can prevent safe SQL inspection, but the file
            // header can still be checked without opening a SQLite connection.
            let context_header = header(data, CONTEXT_DB);
            let inspect_context = match context_header {
                Err(error) if super::files::is_link_error(&error) => {
                    scan.lookup_failed += 1;
                    false
                }
                Err(_) => {
                    context_unreadable = true;
                    false
                }
                // The start takes an empty `mc.db` for damaged when `sessions.db`
                // holds a chat, and creates it again otherwise.
                Ok(None) if has_chats && is_empty_file(data, CONTEXT_DB) => {
                    context_unreadable = true;
                    false
                }
                // Nor does the start create a lost `mc.db` beside its log.
                Ok(None) if is_gone_beside_its_log(data, CONTEXT_DB) => {
                    context_unreadable = true;
                    false
                }
                Ok(_) => true,
            };
            let mut context = data.sidecars(CONTEXT_DB);
            if inspect_context
                && !read_closed_store(
                    data,
                    CONTEXT_DB,
                    &mut context,
                    budget,
                    &mut scan,
                    open,
                    |mut conn| {
                        let normal = read_context(
                            &mut conn,
                            budget,
                            unix_ms,
                            sessions.clear(),
                            &sessions_unknown,
                            findings,
                        )
                        .map(|plans| missing_plans = plans);
                        context_damage.after_read(&mut conn, budget, normal)
                    },
                )
            {
                context_unreadable = true;
            }
            sidecar_evidence(
                data,
                CONTEXT_DB,
                "context",
                &context,
                &mut in_use,
                &mut scan,
            );
        }
    }
    if sessions_unreadable || context_unreadable {
        let mut unreadable = Vec::new();
        if sessions_unreadable {
            record_unreadable(data, &mut unreadable, "sessions", SESSION_DB);
        }
        if context_unreadable {
            record_unreadable(data, &mut unreadable, "context", CONTEXT_DB);
        }
        findings.push(finding(
            "store.unreadable",
            Severity::Error,
            &damage::keep_files(
                "Unreadable database",
                context_unreadable,
                sessions_unreadable,
            ),
            unreadable,
        ));
    }
    // Last, so that a big database of the plugin takes no time from the two
    // that the module needs.
    let old_damage = check_old_database(data, budget, &mut scan);
    scan.damage_incomplete = damage::report(
        data,
        &sessions_damage,
        &context_damage,
        &old_damage,
        findings,
    );
    if !in_use.is_empty() {
        findings.push(finding(
            "store.in_use",
            Severity::Info,
            "Magic Context's stores are in use or were left open by its last run; the version shown is read from disk and may be older. Nothing to do.",
            in_use,
        ));
    }
    let path = journal::path(Path::new(CONTEXT_DB));
    let move_journal = if !scan.expired(budget) {
        match read_journal(data, &path, budget) {
            Ok(contents) => Some(contents),
            Err(JournalError::TooLarge(bytes)) => {
                scan.journal_bytes = Some(bytes);
                None
            }
            Err(JournalError::TimedOut) => {
                scan.timed_out = true;
                None
            }
            #[cfg(windows)]
            Err(JournalError::ReparsePoint) => {
                scan.lookup_failed += 1;
                None
            }
            Err(JournalError::Unreadable) => {
                findings.push(finding(
                    "moves.journal_unreadable",
                    Severity::Error,
                    "Magic Context cannot read its session-move journal and will refuse to serve sessions.",
                    vec![path_evidence("path", data, &path)],
                ));
                None
            }
        }
    } else {
        None
    };
    report_missing_plans(&missing_plans, move_journal.as_ref(), findings);
    scan.expired(budget);
    scan
}

/// The import reads the plugin's tables, so damage behind a good header stops
/// it too. Only the full check has the time to look for that.
fn check_old_database(data: &DataDir, budget: &Budget, scan: &mut StoreScan) -> StoreDamage {
    const OLD: &str = crate::storage_paths::PREVIOUS_CONTEXT_DB;
    let mut damage = StoreDamage::default();
    if budget.is_full() && matches!(header(data, OLD), Ok(Some(_))) {
        let mut sidecars = data.sidecars(OLD);
        read_closed_store(
            data,
            OLD,
            &mut sidecars,
            budget,
            scan,
            immutable,
            |mut conn| damage.after_read(&mut conn, budget, Ok(())),
        );
        scan.old_database_unreadable |= damage.found();
    }
    damage
}

/// Return false only for an unreadable store, not for a live or absent one.
fn read_closed_store(
    data: &DataDir,
    db: &str,
    sidecars: &mut Sidecars,
    budget: &Budget,
    scan: &mut StoreScan,
    open: impl FnOnce(&Path) -> rusqlite::Result<Connection>,
    read: impl FnOnce(Connection) -> rusqlite::Result<()>,
) -> bool {
    if sidecars.clear() && !scan.expired(budget) {
        match store_guard(data, db) {
            Ok(Some(_guard)) if !scan.expired(budget) => {
                let conn = open(&data.path.join(db));
                // Immutable mode prevents writes, not a torn read of a live store.
                // Recheck for a writer before touching any SQL.
                if !scan.expired(budget) {
                    *sidecars = data.sidecars(db);
                    if sidecars.clear() && !scan.expired(budget) {
                        return conn.and_then(read).is_ok() || scan.expired(budget);
                    }
                }
            }
            Err(error) if super::files::is_link_error(&error) => scan.lookup_failed += 1,
            Err(_) => return false,
            _ => (),
        }
    }
    true
}

fn sidecar_evidence(
    data: &DataDir,
    db: &str,
    key: &str,
    sidecars: &Sidecars,
    details: &mut Vec<Evidence>,
    scan: &mut StoreScan,
) {
    scan.lookup_failed += sidecars.lookup_failed;
    if !sidecars.present.is_empty() {
        details.push(code(&format!("{key}_store"), key));
        for suffix in &sidecars.present {
            details.push(path_evidence(
                &format!("{key}_{suffix}"),
                data,
                Path::new(&sidecar(db, suffix)),
            ));
        }
    }
}

fn read_context(
    conn: &mut Connection,
    budget: &Budget,
    unix_ms: i64,
    sessions_closed: bool,
    sessions_unknown: &[String],
    findings: &mut Vec<Finding>,
) -> rusqlite::Result<std::collections::BTreeSet<(String, String)>> {
    attach_progress_handler(conn, budget)?;
    let (found, status) = context_db::schema_compatibility(conn)?;
    if let Some(finding) = context_version(found, status) {
        findings.push(finding);
    }
    if status.can_serve() && sessions_closed && !budget.expired() {
        // A session-store sidecar means the module may still be running, so
        // report sharing state only when neither store has signs of an active writer.
        sharing(conn, unix_ms, findings)?;
        stale_local_moves(conn, unix_ms, findings)?;
        if budget.is_full() {
            damaged_shared_versions(conn, findings)?;
        }
        let plans = retire_left_stored(conn, sessions_unknown, findings)?;
        search_rows_without_owner(conn, findings)?;
        return Ok(plans);
    }
    Ok(Default::default())
}

fn stale_local_moves(
    conn: &Connection,
    unix_ms: i64,
    findings: &mut Vec<Finding>,
) -> rusqlite::Result<()> {
    let moves = crate::move_in::stalled::overdue(conn, unix_ms)?;
    if !moves.is_empty() {
        let chat = |harness: &str, session: &str| {
            let name = format!("{harness}/{session}");
            EvidenceValue::Ref(name[..name.floor_char_boundary(256)].to_owned())
        };
        let mut details = vec![count("count", moves.len() as u64)];
        for (index, movement) in moves.iter().take((MOST_EVIDENCE - 1) / 2).enumerate() {
            let n = index + 1;
            details.push(evidence(
                &format!("source_{n}"),
                chat(&movement.source_harness, &movement.source_session),
            ));
            details.push(evidence(
                &format!("destination_{n}"),
                chat(&movement.destination_harness, &movement.destination_session),
            ));
        }
        findings.push(finding("moves.unfinished_local", Severity::Warning,
            "A chat move has been unfinished for more than 10 minutes. Send the same move request again to finish it.", details));
    }
    Ok(())
}

fn search_rows_without_owner(
    conn: &Connection,
    findings: &mut Vec<Finding>,
) -> rusqlite::Result<()> {
    let rows = conn.query_row(
        "SELECT count(*) FROM message_history_fts WHERE session_id IS NULL",
        [],
        |row| crate::store::read_unsigned(row, 0),
    )?;
    if rows > 0 {
        findings.push(finding(
            "retire.search_rows_without_owner",
            Severity::Info,
            "Some search rows name no chat and cannot be attributed to one; they stay stored.",
            vec![count("rows", rows)],
        ));
    }
    Ok(())
}

/// Chats of a retired agent Entorhinal lists that this computer left
/// stored, whole, because a condition of their delete does not hold: one
/// count with the count of each reason. Apart from them, the moved chats it
/// lists that hold nothing here ([`retire_refs`]).
fn retire_left_stored(
    conn: &Connection,
    sessions_unknown: &[String],
    findings: &mut Vec<Finding>,
) -> rusqlite::Result<std::collections::BTreeSet<(String, String)>> {
    retire_store_not_known(conn, sessions_unknown, findings)?;
    let present: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'retire_chats')",
        [],
        |row| row.get(0),
    )?;
    if !present {
        return Ok(Default::default());
    }
    retire_refs(conn, findings)?;
    retire_list_member(conn, findings)?;
    let moves = crate::retire::move_records::MoveRecords::read(conn)?;
    let unowned: Vec<_> = moves.unowned().collect();
    if !unowned.is_empty() {
        let total: usize = unowned.iter().map(|(_, n)| n).sum();
        let mut details = vec![count("count", total as u64)];
        let legacy = moves.unowned_legacy_count();
        if legacy > 0 {
            details.push(count("legacy_fences_may_hold_summary_text", legacy as u64));
        }
        details.extend(
            unowned
                .into_iter()
                .map(|(family, n)| count(family.trim_end_matches(':'), n as u64)),
        );
        findings.push(finding(
            "retire.unowned_move_records",
            Severity::Warning,
            "Move records that name no owner were left stored. A legacy fence may hold summary text.",
            details,
        ));
    }
    let unknown = crate::retire::metadata::unknown(conn)?;
    if !unknown.is_empty() {
        let mut details = vec![count("count", unknown.values().sum())];
        let slots = (MOST_EVIDENCE - 2) / 2;
        for (i, (family, n)) in unknown.iter().take(slots).enumerate() {
            details.push(code(&format!("family_{}_code", i + 1), &table_code(family)));
            details.push(count(&format!("family_{}_count", i + 1), *n));
        }
        if unknown.len() > slots {
            details.push(count("families_not_shown", (unknown.len() - slots) as u64));
        }
        findings.push(finding(
            "retire.unknown_metadata_families",
            Severity::Warning,
            "Metadata rows in unrecognized key families were left stored.",
            details,
        ));
    }
    let parked: u64 = conn.query_row(
        "SELECT COUNT(*) FROM retire_chats WHERE state = 'parked'",
        [],
        |row| crate::store::read_unsigned(row, 0),
    )?;
    if parked > 0 {
        findings.push(finding(
            "retire.parked",
            Severity::Warning,
            "The delete of some chats of a retired Fonso failed the same way at three starts in a row and is no longer tried; those chats stay closed and part of their data may remain.",
            vec![count("count", parked)],
        ));
    }
    let reasons: Vec<(String, u64)> = conn
        .prepare(
            "SELECT reason, COUNT(*) FROM retire_chats WHERE state = 'left_stored'
              GROUP BY reason ORDER BY reason",
        )?
        .query_map([], |row| {
            Ok((row.get(0)?, crate::store::read_unsigned(row, 1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let total: u64 = reasons.iter().map(|(_, n)| n).sum();
    let missing_plans = crate::retire::rows::missing_plan_records(conn)?;
    if total > 0 {
        let mut details = vec![count("count", total)];
        details.extend(reasons.iter().map(|(reason, n)| count(reason, *n)));
        // Chats left stored while a move's plan is unfinished: the plans,
        // so a mover that died is found and resumed. Gathered first, so
        // their count and their first names keep a place when the unknown
        // parts of a store are named too.
        let plans = if reasons
            .iter()
            .any(|(reason, _)| reason == crate::retire::deciding::MOVE_UNFINISHED)
        {
            let sessions: Vec<String> = conn
                .prepare(
                    "SELECT session FROM retire_chats
                      WHERE state = 'left_stored' AND reason = ?1 ORDER BY session",
                )?
                .query_map([crate::retire::deciding::MOVE_UNFINISHED], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut plans = std::collections::BTreeSet::new();
            for session in sessions {
                let mut indexed = crate::retire::rows::unfinished_plans(conn, &session)?;
                indexed.retain(|name| !missing_plans.contains(&(session.clone(), name.clone())));
                if indexed.is_empty() {
                    plans.extend(moves.unfinished_keys(&session).map(str::to_owned));
                } else {
                    plans.extend(indexed);
                }
            }
            plans
        } else {
            std::collections::BTreeSet::new()
        };
        if !plans.is_empty() {
            details.push(count("unfinished_plans", plans.len() as u64));
        }
        // Chats left stored because a store holds tables this build does
        // not know: name the tables, so the inventory can name them. With
        // plans to name as well, they get half of the places left.
        if reasons
            .iter()
            .any(|(reason, _)| reason == crate::retire::decide::STORE_NOT_KNOWN)
        {
            let context = crate::retire::decide::unknown_tables(conn)?;
            let mut room = MOST_EVIDENCE.saturating_sub(details.len());
            if !plans.is_empty() {
                room /= 2;
            }
            details.extend(unknown_parts(&context, sessions_unknown, room));
        }
        let room = MOST_EVIDENCE.saturating_sub(details.len());
        for (n, plan) in plans.iter().take(room.min(20)).enumerate() {
            details.push(code(
                &format!("unfinished_plan_{}_code", n + 1),
                &table_code(plan),
            ));
        }
        findings.push(finding(
            "retire.left_stored",
            Severity::Info,
            "Some chats of a retired Fonso were left stored on this computer, because a condition of their delete does not hold.",
            details,
        ));
    }
    Ok(missing_plans)
}

fn report_missing_plans(
    names: &std::collections::BTreeSet<(String, String)>,
    journal: Option<&journal::Contents>,
    findings: &mut Vec<Finding>,
) {
    use cortexkit_role_agent_data::step::Step;
    use journal::MovingState;

    if names.is_empty() {
        return;
    }
    let mut explained = std::collections::BTreeMap::new();
    if let Some(journal) = journal {
        for (cut, record) in &journal.cuts {
            if record.step != Step::Imported {
                continue;
            }
            for item in &record.imported {
                let Some(moving) = journal
                    .session(&item.runner, &item.harness, &item.session)
                    .and_then(|entry| entry.moving.as_ref())
                    .filter(|moving| &moving.cut == cut)
                else {
                    continue;
                };
                let activated = match (moving.state, record.activate_request.is_some()) {
                    (MovingState::Activating, true) => true,
                    // Activation can write the retire hold before updating
                    // the journal. Until that update, it still looks staged.
                    (MovingState::Staged, false) => false,
                    _ => continue,
                };
                let key = crate::agent_data::install::key(cut, &item.harness, &item.session);
                explained.insert((item.session.clone(), key), activated);
            }
        }
    }
    let (mut absent, mut starting, mut installing) = (0, 0, 0);
    for pair in names {
        match explained.get(pair) {
            Some(true) => installing += 1,
            Some(false) => starting += 1,
            None if journal.is_none() && pair.1.starts_with("agent_data_install:") => starting += 1,
            None => absent += 1,
        }
    }
    for (n, key, severity, message) in [
        (
            absent,
            "retire.missing_move_record",
            Severity::Warning,
            "A retire hold names a move or restore that no longer has a record.",
        ),
        (
            starting,
            "retire.restore_may_be_starting",
            Severity::Info,
            "A retire hold with no progress record may be a restore that is starting.",
        ),
        (
            installing,
            "retire.restore_in_progress",
            Severity::Info,
            "A retire hold belongs to a restore in progress.",
        ),
    ] {
        if n > 0 {
            findings.push(finding(key, severity, message, vec![count("count", n)]));
        }
    }
}

/// The tables of either store this build does not fully know, by the same
/// check a retire makes before its first write in a round. While there is
/// one, retire deletes nothing: such a table may hold a chat's rows the
/// delete would leave behind, and a store of an earlier build's shape may
/// lack a table retire writes to.
fn retire_store_not_known(
    conn: &Connection,
    sessions_unknown: &[String],
    findings: &mut Vec<Finding>,
) -> rusqlite::Result<()> {
    let context = crate::retire::decide::unknown_tables(conn)?;
    if context.is_empty() && sessions_unknown.is_empty() {
        return Ok(());
    }
    let mut details = vec![count(
        "count",
        (context.len() + sessions_unknown.len()) as u64,
    )];
    let room = MOST_EVIDENCE.saturating_sub(details.len());
    details.extend(unknown_parts(&context, sessions_unknown, room));
    findings.push(finding(
        "retire.store_not_known",
        Severity::Warning,
        "A store holds tables or triggers this build does not fully know, so retire deletes no chat of a retired Fonso until the module is updated.",
        details,
    ));
    Ok(())
}

/// Moved chats of a retired agent that were never opened here and for which
/// this computer holds nothing to delete, by what was found.
fn retire_refs(conn: &Connection, findings: &mut Vec<Finding>) -> rusqlite::Result<()> {
    let present: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'retire_refs')",
        [],
        |row| row.get(0),
    )?;
    if !present {
        return Ok(());
    }
    let found: Vec<(String, u64)> = conn
        .prepare("SELECT found, COUNT(*) FROM retire_refs GROUP BY found ORDER BY found")?
        .query_map([], |row| {
            Ok((row.get(0)?, crate::store::read_unsigned(row, 1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let total: u64 = found.iter().map(|(_, n)| n).sum();
    if total > 0 {
        let mut details = vec![count("count", total)];
        details.extend(found.iter().map(|(found, n)| count(found, *n)));
        findings.push(finding(
            "retire.moved_chats_not_here",
            Severity::Info,
            "Some moved chats of a retired Fonso were never opened on this computer and nothing of them was found to delete here.",
            details,
        ));
    }
    Ok(())
}

/// The module's last recorded observation that Entorhinal's list of retired
/// agents' chats has a member this build does not know. Such a list is never
/// acted on, so retire stays paused until the module is updated. The doctor
/// reads the store while the module is stopped, so this is what the module
/// last saw, with when it first saw it, not the present state.
fn retire_list_member(conn: &Connection, findings: &mut Vec<Finding>) -> rusqlite::Result<()> {
    let Some((path, since_ms)) = crate::retire::rows::unknown_member(conn)? else {
        return Ok(());
    };
    let path = match table_code(&path) {
        coded if coded.is_empty() => "-".to_owned(),
        coded => coded,
    };
    findings.push(finding(
        "retire.list_member_unknown",
        Severity::Warning,
        "When last seen, chats of retired Fonsos were not being cleaned up: Fonsos and Projects lists them in a form this version of Magic Context doesn't know. A newer version resumes it.",
        vec![
            code("member_path_code", &path),
            evidence(
                "since",
                EvidenceValue::TimestampMs(u64::try_from(since_ms).unwrap_or(0)),
            ),
        ],
    ));
    Ok(())
}

/// The details that name what of the two stores a retire does not fully
/// know (`context` and `sessions` are [`crate::retire::decide::unknown_tables_in`]'s
/// entries): each table as `unknown_table_<n>_code` (`store.table`), each
/// trigger as `unknown_trigger_<n>_code` (`store.table.trigger`, the table
/// it is on and its name). A finding holds at most [`MOST_EVIDENCE`]
/// details, so at most `room` details are returned. When not every part
/// fits, the shown names are shared in turn between the four kinds (the
/// first store's tables and triggers, the session store's tables and
/// triggers), so a long list of one kind does not hide the others, and a
/// last detail `not_shown` says how many parts are not named.
fn unknown_parts(context: &[String], sessions: &[String], room: usize) -> Vec<Evidence> {
    let kinds: [Vec<(&str, &String)>; 4] = [
        tables_of("context", context, false),
        tables_of("context", context, true),
        tables_of("sessions", sessions, false),
        tables_of("sessions", sessions, true),
    ];
    let total: usize = kinds.iter().map(Vec::len).sum();
    // One place for the count of what is not named, when not all fit.
    let names = if total > room {
        room.saturating_sub(1)
    } else {
        total
    };
    let mut shares = [0usize; 4];
    let mut given = 0;
    while given < names {
        for (share, kind) in shares.iter_mut().zip(&kinds) {
            if given < names && *share < kind.len() {
                *share += 1;
                given += 1;
            }
        }
    }
    let mut details = Vec::new();
    let (mut tables, mut triggers) = (0, 0);
    for (kind, share) in kinds.iter().zip(shares) {
        for (store, entry) in kind.iter().take(share) {
            match crate::retire::decide::trigger_entry(entry) {
                Some((trigger, table)) => {
                    triggers += 1;
                    details.push(code(
                        &format!("unknown_trigger_{triggers}_code"),
                        &table_code(&format!("{store}.{table}.{trigger}")),
                    ));
                }
                None => {
                    tables += 1;
                    details.push(code(
                        &format!("unknown_table_{tables}_code"),
                        &table_code(&format!("{store}.{entry}")),
                    ));
                }
            }
        }
    }
    if total > given && room > 0 {
        details.push(count("not_shown", (total - given) as u64));
    }
    details
}

/// The entries of one store's list of unknown parts that are triggers
/// (`triggers`) or tables, with the store's name.
fn tables_of<'a>(
    store: &'static str,
    entries: &'a [String],
    triggers: bool,
) -> Vec<(&'static str, &'a String)> {
    entries
        .iter()
        .filter(|entry| crate::retire::decide::trigger_entry(entry).is_some() == triggers)
        .map(|entry| (store, entry))
        .collect()
}

/// How many details one doctor finding may hold (`cortexkit-doctor`'s
/// limit).
const MOST_EVIDENCE: usize = 16;

/// A table name as a doctor code value: lower case, with any other byte a
/// code can't hold shown as `-`, at most 64 bytes.
pub(super) fn table_code(name: &str) -> String {
    name.chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect()
}

pub(super) fn attach_progress_handler(
    conn: &mut Connection,
    budget: &Budget,
) -> rusqlite::Result<()> {
    budget.attach_progress_handler(conn, budget.limits.map(|limits| limits.deadline))
}

fn record_unreadable(data: &DataDir, details: &mut Vec<Evidence>, key: &str, db: &str) {
    details.push(code(&format!("{key}_store"), key));
    details.push(path_evidence(&format!("{key}_path"), data, Path::new(db)));
}

pub(super) fn header(data: &DataDir, db: &str) -> io::Result<Option<u32>> {
    let Some(mut file) = open_store(data, db)? else {
        return Ok(None);
    };
    read_header(&mut file)
}

fn is_empty_file(data: &DataDir, db: &str) -> bool {
    open_store(data, db)
        .ok()
        .flatten()
        .and_then(|file| file.metadata().ok())
        .is_some_and(|file| file.len() == 0)
}

/// The same rule as `context_store_startup::is_gone_beside_its_log`, for a
/// folder the doctor holds open.
fn is_gone_beside_its_log(data: &DataDir, db: &str) -> bool {
    matches!(open_store(data, db), Ok(None))
        && open_store(data, &format!("{db}-wal"))
            .ok()
            .flatten()
            .and_then(|log| log.metadata().ok())
            .is_some_and(|log| log.len() > crate::context_store_startup::LOG_HEADER)
}

/// Whether the plugin's database is there but doesn't begin like one. The
/// health report names it too, but nobody looks there while the module runs
/// normally. A link, or a file that can't be opened, says nothing about the
/// contents.
fn old_header_is_unreadable(data: &DataDir) -> bool {
    header(data, crate::storage_paths::PREVIOUS_CONTEXT_DB).is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
        )
    })
}

#[cfg(unix)]
fn open_store(data: &DataDir, db: &str) -> io::Result<Option<File>> {
    Ok(regular_file(&data.fd, OsStr::new(db))?)
}

#[cfg(windows)]
fn open_store(data: &DataDir, db: &str) -> io::Result<Option<File>> {
    data.regular_file(db)
}

#[cfg(unix)]
fn store_guard(data: &DataDir, db: &str) -> io::Result<Option<()>> {
    header(data, db).map(|version| version.map(|_| ()))
}

#[cfg(windows)]
fn store_guard(data: &DataDir, db: &str) -> io::Result<Option<File>> {
    let Some(mut file) = open_store(data, db)? else {
        return Ok(None);
    };
    // Keep the non-share-delete handle while SQLite opens this path so the
    // checked file cannot be renamed out from under the immutable connection.
    Ok(read_header(&mut file)?.map(|_| file))
}

fn read_header(file: &mut File) -> io::Result<Option<u32>> {
    let mut header = [0; 100];
    // SQLite treats a zero-length file as empty, not as a malformed header.
    if file.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    file.read_exact(&mut header[1..])?;
    if !header.starts_with(b"SQLite format 3\0") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(u32::from_be_bytes(
        header[60..64].try_into().expect("four version bytes"),
    )))
}

fn context_version(found: i64, status: Compatibility) -> Option<Finding> {
    // This store tracks versions in the migration ledger, not user_version.
    // Use the same query as the serving opener, and the same oldest and
    // newest versions it accepts.
    let supported = i64::from(context_db::SCHEMA_VERSION);
    let oldest = i64::from(context_db::PLUGIN_SCHEMA_VERSION);
    let (id, severity, summary, name, fence) = if status == Compatibility::AheadUsable {
        return Some(ahead_usable(
            "store.context.ahead_usable",
            found,
            context_db::SCHEMA_VERSION,
        ));
    } else if status == Compatibility::TooNew {
        (
            "store.context.too_new",
            Severity::Error,
            "The context store is newer than this version of Magic Context can read. Run `ck upgrade` to install the newest release.",
            "supported_version",
            supported,
        )
    } else if found < oldest {
        (
            "store.context.too_old",
            Severity::Error,
            "mc.db is older than the schema that Magic Context can upgrade. The store of Legacy Magic Context belongs in context.db.",
            "oldest_supported_version",
            oldest,
        )
    } else if found < supported {
        (
            "store.context.upgrade_pending",
            Severity::Info,
            "Magic Context will upgrade the context store the next time it starts.",
            "current_version",
            supported,
        )
    } else {
        return None;
    };
    Some(finding(id, severity, summary, versions(found, name, fence)))
}

fn ahead_usable(id: &str, found: i64, supported: u32) -> Finding {
    finding(
        id,
        Severity::Info,
        "A newer version migrated this store; this version of Magic Context can still use it.",
        versions(found, "supported_version", i64::from(supported)),
    )
}

fn versions(found: i64, name: &str, fence: i64) -> Vec<Evidence> {
    let version = |key, value: i64| evidence(key, EvidenceValue::Version(value.to_string()));
    vec![version("found_version", found), version(name, fence)]
}

enum JournalError {
    TooLarge(u64),
    TimedOut,
    Unreadable,
    #[cfg(windows)]
    ReparsePoint,
}

#[cfg(unix)]
fn open_journal(data: &DataDir, path: &Path) -> Result<Option<File>, JournalError> {
    let Some(folder) = child_dir(&data.fd, path.parent().expect("journal parent").as_os_str())
        .map_err(|_| JournalError::Unreadable)?
    else {
        return Ok(None);
    };
    regular_file(&folder, path.file_name().expect("journal filename"))
        .map_err(|_| JournalError::Unreadable)
}

#[cfg(windows)]
fn open_journal(data: &DataDir, path: &Path) -> Result<Option<File>, JournalError> {
    data.journal_file(path).map_err(|error| {
        if super::files::is_link_error(&error) {
            JournalError::ReparsePoint
        } else {
            JournalError::Unreadable
        }
    })
}

fn read_journal(
    data: &DataDir,
    path: &Path,
    budget: &Budget,
) -> Result<journal::Contents, JournalError> {
    let Some(file) = open_journal(data, path)? else {
        return Ok(journal::Contents::default());
    };
    let len = file.metadata().map_err(|_| JournalError::Unreadable)?.len();
    let limit = budget.journal_limit();
    if limit.is_some_and(|limit| len > limit) {
        return Err(JournalError::TooLarge(len));
    }
    // Also bound the read if the file grows after the size observation.
    let mut limited = (&file).take(limit.map_or(u64::MAX, |limit| limit + 1));
    let mut bytes = Vec::with_capacity(len.min(64 * 1024) as usize);
    let mut buffer = [0; 8192];
    loop {
        if budget.expired() {
            return Err(JournalError::TimedOut);
        }
        match limited.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buffer[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(JournalError::Unreadable),
        }
    }
    if limit.is_some_and(|limit| bytes.len() as u64 > limit) {
        let observed = bytes.len() as u64;
        let len = file
            .metadata()
            .map_or(observed, |meta| meta.len().max(observed));
        return Err(JournalError::TooLarge(len));
    }
    if budget.expired() {
        return Err(JournalError::TimedOut);
    }
    journal::parse(&bytes).map_err(|_| JournalError::Unreadable)
}

fn sharing(conn: &Connection, unix_ms: i64, findings: &mut Vec<Finding>) -> rusqlite::Result<()> {
    use mc_db::shared_store::{
        change_over::{stage, started, Stage},
        queued_changes,
    };
    let stage = if started(conn)? {
        stage(conn)?
    } else {
        Stage::Legacy
    };
    if let Some(report) = crate::replica::join_history::last_observed(conn)? {
        findings.push(finding(
            "sharing.join_history_diverged",
            Severity::Warning,
            "When last seen, memory sharing was paused: the joined computers recorded here don't match those in Fonsos and Projects, whose data was probably restored from an older backup.",
            vec![
                count("seq", report.conflict.seq.max(0) as u64),
                code("difference", report.conflict.form.code()),
                evidence("last_observed_at", EvidenceValue::TimestampMs(u64::try_from(report.observed_at_ms).unwrap_or_default().min(WIRE_MAX_INTEGER))),
            ],
        ));
    }
    if let Some(since) = crate::replica::sharing::join_history_unreadable_since(conn)? {
        let waiting = match stage {
            Stage::Done(_) => queued_changes(conn)?,
            Stage::Converting | Stage::Legacy => crate::replica::sharing::backlog(conn)?.0,
        };
        let changes = if waiting == 1 { "change" } else { "changes" };
        // A finding's summary holds at most 200 characters.
        findings.push(finding(
            "sharing.join_history_unreadable",
            Severity::Warning,
            &format!("When last seen, memory sharing was paused: Magic Context can't read which computers have joined from Fonsos and Projects (it needs 0.1.105 or later). {waiting} {changes} waiting."),
            vec![
                count("waiting_changes", waiting),
                evidence("observed_since", EvidenceValue::TimestampMs(u64::try_from(since).unwrap_or_default().min(WIRE_MAX_INTEGER))),
            ],
        ));
    }
    if crate::replica::FEATURE && crate::replica::sharing::last_observed_not_set_up(conn)? {
        findings.push(finding(
            "sharing.not_set_up",
            Severity::Info,
            "The last hub check found no hub on this computer. Run `ck upgrade` to set one up.",
            Vec::new(),
        ));
    }
    match stage {
        Stage::Done(_) => {
            sharing_queued(findings, queued_changes(conn)?);
            return Ok(());
        }
        Stage::Converting => return Ok(()),
        Stage::Legacy => {}
    }
    let (auth_reject_count, newest_reject_at) =
        crate::replica::epochs::authentication_rejects(conn)?;
    if let Some(newest) = newest_reject_at {
        findings.push(finding(
            "sharing.authentication_rejects",
            Severity::Warning,
            "This counts shared records skipped here in the last 30 days because this computer's keys could not open them. The records remain on the hub.",
            vec![
                count("count", auth_reject_count),
                evidence("newest_reject_at", EvidenceValue::TimestampMs(newest.min(WIRE_MAX_INTEGER))),
            ],
        ));
    }
    let hold: Option<(u64, i64)> = conn
        .query_row(
            "SELECT held_epoch, held_since FROM replica_state
          WHERE id = 1 AND held_epoch >= 0 AND held_since > 0",
            [],
            |row| Ok((crate::store::read_unsigned(row, 0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((epoch, since)) = hold {
        let age = unix_ms.saturating_sub(since);
        if age > HOUR_MS {
            findings.push(finding(
                "sharing.held",
                Severity::Warning,
                "Memory sharing has been held for more than an hour because a key is missing.",
                vec![
                    evidence(
                        "hours_held",
                        EvidenceValue::Ratio(age as f64 / HOUR_MS as f64),
                    ),
                    count("key_number", epoch),
                ],
            ));
        }
    }
    let joined: bool = conn.query_row(
        "SELECT joined_at IS NOT NULL FROM replica_state WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    if !joined {
        return Ok(());
    }
    const SENDABLE: &str = "('pending', 'sending')";
    let unsent: u64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM replica_outbox WHERE state IN {SENDABLE}"),
        [],
        |row| crate::store::read_unsigned(row, 0),
    )?;
    let sendable = unsent - local_only_outbox_count(conn, SENDABLE)?;
    sharing_queued(findings, sendable);
    Ok(())
}

/// Reads every stored version, so only the full check has the time for it.
/// The page check can't see this damage: the pages around it are sound.
fn damaged_shared_versions(conn: &Connection, findings: &mut Vec<Finding>) -> rusqlite::Result<()> {
    if !mc_db::shared_store::change_over::started(conn)? {
        return Ok(());
    }
    let damaged = mc_db::shared_store::damaged_versions(conn)?;
    if damaged.is_empty() {
        return Ok(());
    }
    let mut details = vec![count("count", damaged.len() as u64)];
    details.extend(
        damaged
            .iter()
            .take(10)
            .enumerate()
            .map(|(i, id)| code(&format!("memory_{}_code", i + 1), &table_code(id))),
    );
    findings.push(finding(
        "sharing.damaged_versions",
        Severity::Warning,
        "Stored versions of shared memories are damaged. Sharing goes on without them.",
        details,
    ));
    Ok(())
}

fn sharing_queued(findings: &mut Vec<Finding>, count_waiting: u64) {
    if count_waiting > 0 {
        findings.push(finding(
            "sharing.unsent",
            Severity::Info,
            "Magic Context has changes queued for the other computers.",
            vec![count("count", count_waiting)],
        ));
    }
}

#[cfg(test)]
#[path = "stores_retire_tests.rs"]
mod retire_tests;

#[cfg(test)]
#[path = "install_marker_tests.rs"]
mod install_marker_tests;
