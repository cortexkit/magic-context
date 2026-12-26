use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use cortexkit_role_compaction::view::EditOp;
use mc_module::context_db::ContextDb;
use mc_module::move_in::{inspect_runner_list, move_in, MoveRequest};
use mc_module::pass::Settings;
use mc_module::storage_paths::{context_db_path, store_path};
use mc_module::store::Store;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::json;

pub(super) fn rehearse(
    input: &Path,
    source: &str,
    target: &str,
    list: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let request: MoveRequest = serde_json::from_reader(std::fs::File::open(list)?)?;
    let dest = &request.session;
    let from = request.source_harness.as_deref().unwrap_or(&dest.harness);
    let source_id = request.source_session.as_deref().unwrap_or(&dest.session);
    if !request.translates_ids()
        || source != format!("{from}/{source_id}")
        || target != format!("{}/{}", dest.harness, dest.session)
    {
        return Err("expected a translated runner move request matching both session keys".into());
    }
    let copy = tempfile::tempdir()?;
    let input = input.canonicalize()?;
    let context = copy.path().join("context.db");
    let sessions = copy.path().join("sessions.db");
    let live_context = context_db_path()?;
    let live_sessions = store_path(&live_context)?;
    reject_live(&input, [&live_context, &live_sessions])?;
    for (name, path) in [("context.db", &context), ("sessions.db", &sessions)] {
        let source = input.join(name);
        let metadata = std::fs::symlink_metadata(&source)?;
        if !metadata.file_type().is_file() || is_hard_link(&metadata) {
            return Err(format!("{} must be an independent file", source.display()).into());
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = input.join(format!("{name}{suffix}"));
            if sidecar.try_exists()? {
                return Err(format!(
                    "{} exists; give the rehearsal closed SQLite copies",
                    sidecar.display()
                )
                .into());
            }
        }
        std::fs::copy(source, path)?;
    }
    let journal = input.join("agent-data/journal.json");
    if journal.try_exists()? {
        let metadata = std::fs::symlink_metadata(&journal)?;
        if !metadata.file_type().is_file()
            || is_hard_link(&metadata)
            || journal.parent().unwrap().canonicalize()? != input.join("agent-data")
        {
            return Err("the copied agent-data journal must be an independent file".into());
        }
        std::fs::create_dir(copy.path().join("agent-data"))?;
        std::fs::copy(journal, copy.path().join("agent-data/journal.json"))?;
    }
    let db = ContextDb::open_for_move(&context)?;
    let store = Store::open_for_move(&sessions)?;
    let obstacles = inspect_runner_list(&db, &store, &request)?;
    if !obstacles.details.is_empty() {
        println!("{}", serde_json::to_string_pretty(&obstacles)?);
        return Err("preflight refused the copy; no move was staged".into());
    }
    let moved = move_in(db, &store, &Settings::default().into(), &request)?;
    let cut = moved.view.edits.iter().find_map(|edit| match &edit.op {
        EditOp::Cut { through } => Some(through),
        _ => None,
    });
    let counts = counts(&context, &dest.harness, &dest.session)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "target": dest, "cut": cut, "tag_checkpoint": moved.tag_checkpoint,
            "fallback_ranges": moved.fallback_ranges, "consolidated_blocks": moved.consolidated_blocks,
            "obstacles": obstacles, "context_rows": counts, "sessions_rows": store.session_rows(dest)?.as_object()
                .into_iter().flatten().map(|(table, rows)| (table, rows.as_array().map(Vec::len).or_else(|| rows.as_object().map(serde_json::Map::len)).unwrap_or(0))).collect::<BTreeMap<_,_>>(),
        }))?
    );
    Ok(())
}

fn reject_live(input: &Path, live: [&PathBuf; 2]) -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from));
    if home.is_some_and(|home| input.starts_with(home.join(".local/share/cortexkit")))
        || live.iter().any(|path| {
            path.parent()
                .and_then(|dir| dir.canonicalize().ok())
                .as_deref()
                == Some(input)
        })
    {
        return Err("the rehearsal only opens independent copies outside the configured live store directories".into());
    }
    Ok(())
}

#[cfg(unix)]
fn is_hard_link(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink() != 1
}

#[cfg(not(unix))]
fn is_hard_link(_metadata: &std::fs::Metadata) -> bool {
    false
}

fn counts(path: &Path, harness: &str, session: &str) -> rusqlite::Result<BTreeMap<String, i64>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = db.prepare(
        "SELECT m.name, p.name, EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name='harness')
           FROM sqlite_master m JOIN pragma_table_info(m.name) p
           WHERE m.type='table' AND p.name IN ('session_id','source_session_id')",
    )?;
    let tables = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, bool>(2)?,
        ))
    })?;
    let mut counts = BTreeMap::new();
    for table in tables {
        let (table, owner, scoped) = table?;
        let filter = if scoped {
            " AND harness=?2"
        } else {
            " AND ?2 IS NOT NULL"
        };
        let name = table.replace('"', "\"\"");
        let count = db.query_row(
            &format!("SELECT count(*) FROM \"{name}\" WHERE {owner}=?1{filter}"),
            params![session, harness],
            |row| row.get::<_, i64>(0),
        )?;
        if count != 0 {
            *counts.entry(table).or_default() += count;
        }
    }
    for (name, sql) in [
        ("memory_pending_facts", "SELECT count(*) FROM memory_pending_facts f JOIN memory_publications p USING(publication_id) WHERE p.source_session_id=?1"),
        ("memory_fact_block_links", "SELECT count(*) FROM memory_fact_block_links l JOIN memory_fact_blocks b ON b.id=l.block_id WHERE b.source_session_id=?1"),
        ("primers (provenance)", "SELECT count(*) FROM primers WHERE EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(source_candidate_provenance) THEN source_candidate_provenance ELSE '[]' END) AS cite WHERE CASE WHEN cite.type='object' THEN json_extract(cite.value,'$.session_id') END=?1)"),
    ] {
        let count = db.query_row(sql, [session], |row| row.get::<_, i64>(0))?;
        if count != 0 {
            counts.insert(name.into(), count);
        }
    }
    Ok(counts)
}

#[cfg(test)]
use mc_module::context_db::open_connection;
#[cfg(test)]
use mc_module::store::Durable;
#[cfg(test)]
#[path = "../../src/move_in/thalamus_fixture_tests.rs"]
mod thalamus_fixture;
#[cfg(test)]
#[path = "../../src/move_in/thalamus_reverse_fixture_tests.rs"]
mod thalamus_reverse_fixture;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_move_rehearsal_accepts_the_thalamus_recording() {
        let request: MoveRequest = serde_json::from_reader(thalamus_fixture::RECORDING).unwrap();
        let dir = thalamus_fixture::fixture(&request);
        let list = dir.path().join("move.json");
        std::fs::write(&list, thalamus_fixture::RECORDING).unwrap();
        let bytes = || {
            ["context.db", "sessions.db"].map(|name| std::fs::read(dir.path().join(name)).unwrap())
        };
        let before = bytes();
        let source = thalamus_fixture::source(&request);
        let target = &request.session;
        rehearse(
            dir.path(),
            &format!("{}/{}", source.harness, source.session),
            &format!("{}/{}", target.harness, target.session),
            &list,
        )
        .unwrap();
        assert!(bytes() == before, "the rehearsal modified its input copies");
    }

    #[test]
    fn runner_move_rehearsal_accepts_the_thalamus_reverse_recording() {
        let request: MoveRequest =
            serde_json::from_reader(thalamus_reverse_fixture::RECORDING).unwrap();
        let dir = thalamus_reverse_fixture::fixture(&request);
        let list = dir.path().join("move.json");
        std::fs::write(&list, thalamus_reverse_fixture::RECORDING).unwrap();
        let bytes = || {
            ["context.db", "sessions.db"].map(|name| std::fs::read(dir.path().join(name)).unwrap())
        };
        let before = bytes();
        let source = thalamus_reverse_fixture::source(&request);
        let target = &request.session;
        // `rehearse` fails if its read-only first pass reports any obstacle.
        rehearse(
            dir.path(),
            &format!("{}/{}", source.harness, source.session),
            &format!("{}/{}", target.harness, target.session),
            &list,
        )
        .unwrap();
        assert!(bytes() == before, "the rehearsal modified its input copies");
    }

    #[test]
    fn runner_move_rehearsal_moves_the_disposable_copy_only() {
        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("context.db");
        let sessions = dir.path().join("sessions.db");
        ContextDb::create_for_tests(&context).unwrap();
        Store::open(&sessions).unwrap();
        mc_module::context_db::open_connection(&context, Default::default()).unwrap().execute_batch(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES ('oc-synthetic','opencode2',1,1,6,'oc-1','oc-6','Sample summary','Sample text','Sample text',1);"
        ).unwrap();
        let list = dir.path().join("move.json");
        std::fs::write(
            &list,
            include_str!("../../testdata/harness-change-move/forward.json"),
        )
        .unwrap();
        let bytes = || {
            [
                std::fs::read(&context).unwrap(),
                std::fs::read(&sessions).unwrap(),
            ]
        };
        let before = bytes();
        rehearse(
            dir.path(),
            "opencode2/oc-synthetic",
            "claude-code/cc-synthetic",
            &list,
        )
        .unwrap();
        assert!(bytes() == before, "the rehearsal modified its input copies");
    }
}
