use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

pub(crate) const PHASE: &str = "renumber/message_history_fts";
pub(crate) const REKEY: &str =
    "UPDATE message_history_fts SET session_id=?1, message_ordinal=?2, message_id=?3
                     WHERE rowid=?4 AND session_id=?5 AND message_id=?6 AND message_ordinal=?7";
pub(crate) const REKEY_CLOSED: &str =
    "UPDATE message_history_fts SET session_id=?1 WHERE rowid=?2 AND session_id=?3 AND message_ordinal=?4 AND message_id=?5";
pub(crate) const REKEY_CONTENT: &str =
    "UPDATE message_history_fts SET session_id=?1,message_ordinal=?2,message_id=?3,content=?4
                     WHERE rowid=?5 AND session_id=?6 AND message_id=?7 AND message_ordinal=?8";
pub(crate) const DELETE: &str = "DELETE FROM message_history_fts WHERE rowid=?1 AND session_id=?2 AND message_id=?3 AND message_ordinal=?4";

pub(crate) const PUBLIC_UPDATE: &str =
    "UPDATE message_history_fts SET message_ordinal=?1 WHERE rowid=?2 AND session_id=?3 AND message_id=?4 AND message_ordinal=?5";
const CONTENT_UPDATE: &str = "UPDATE message_history_fts_content SET c1=?1 WHERE id=?2 AND EXISTS (
    SELECT 1 FROM message_history_fts WHERE rowid=?2 AND session_id=?3 AND message_id=?4 AND message_ordinal=?5)";

const LEGACY_PUBLIC_UPDATE: &str =
    "UPDATE message_history_fts SET message_ordinal = ?1 WHERE rowid = ?2";
const LEGACY_CONTENT_UPDATE: &str = "UPDATE message_history_fts_content SET c1 = ?1 WHERE id = ?2";
const BODY_BYTES_BY_ROWID: &str =
    "SELECT COALESCE(length(CAST(mc_cjk_split(content) AS BLOB)),0) FROM message_history_fts WHERE rowid=?1";
const MATCHED_BODY_BYTES: &str = "SELECT COALESCE(length(CAST(mc_cjk_split(content) AS BLOB)),0)
    FROM message_history_fts WHERE rowid=?1 AND session_id=?2 AND message_id=?3 AND message_ordinal=?4";

/// Saved moves name the original statements. Keep their spellings readable,
/// but normalize the indexed text when a replay carries it to its new owner.
pub(super) fn split_rekey(sql: &str) -> Option<&'static str> {
    match sql {
        REKEY => Some("UPDATE message_history_fts SET session_id=?1, message_ordinal=?2, message_id=?3, content=mc_cjk_split(content)
                     WHERE rowid=?4 AND session_id=?5 AND message_id=?6 AND message_ordinal=?7"),
        REKEY_CONTENT => Some("UPDATE message_history_fts SET session_id=?1,message_ordinal=?2,message_id=?3,content=mc_cjk_split(?4)
                     WHERE rowid=?5 AND session_id=?6 AND message_id=?7 AND message_ordinal=?8"),
        _ => None,
    }
}

pub(super) fn is_ordinal_update(sql: &str) -> bool {
    matches!(
        sql,
        PUBLIC_UPDATE | CONTENT_UPDATE | LEGACY_PUBLIC_UPDATE | LEGACY_CONTENT_UPDATE
    )
}

pub(super) fn replay_ordinal_update(sql: &str, validated: &'static str) -> &'static str {
    match (sql, validated) {
        (LEGACY_PUBLIC_UPDATE | LEGACY_CONTENT_UPDATE, CONTENT_UPDATE) => LEGACY_CONTENT_UPDATE,
        (LEGACY_PUBLIC_UPDATE | LEGACY_CONTENT_UPDATE, _) => LEGACY_PUBLIC_UPDATE,
        _ => validated,
    }
}

pub(crate) fn body_bytes(conn: &Connection, rowid: i64) -> rusqlite::Result<usize> {
    Ok(conn
        .prepare_cached(BODY_BYTES_BY_ROWID)?
        .query_row([rowid], |row| crate::store::read_unsigned(row, 0))
        .optional()?
        .unwrap_or(0))
}

/// A guarded move reads these sizes after activation, outside the write
/// lock. The old indexer can no longer replace the rows named in the plan.
/// An unknown spelling has no size; a known statement that misses has size zero.
pub(super) fn replay_body_bytes(
    conn: &Connection,
    original_sql: &str,
    args: &[Value],
    ordinal_update: &'static str,
) -> Result<Option<usize>, String> {
    let sql = if is_ordinal_update(original_sql) {
        replay_ordinal_update(original_sql, ordinal_update)
    } else {
        original_sql
    };
    let invalid = || "move_progress_invalid: expected a keyed FTS statement".to_owned();
    if sql == REKEY_CLOSED {
        let id = args.get(1).and_then(Value::as_i64).ok_or_else(invalid)?;
        return body_bytes(conn, id)
            .map(Some)
            .map_err(|error| error.to_string());
    }
    let identity = match sql {
        REKEY => args.get(3..7),
        REKEY_CONTENT => args.get(4..8),
        PUBLIC_UPDATE => args.get(1..5),
        LEGACY_PUBLIC_UPDATE => {
            let id = args.get(1).and_then(Value::as_i64).ok_or_else(invalid)?;
            return body_bytes(conn, id)
                .map(Some)
                .map_err(|error| error.to_string());
        }
        CONTENT_UPDATE | LEGACY_CONTENT_UPDATE | DELETE => return Ok(Some(0)),
        _ => return Ok(None),
    }
    .ok_or_else(invalid)?;
    let id = identity[0].as_i64().ok_or_else(invalid)?;
    let session = identity[1].as_str().ok_or_else(invalid)?;
    let mid = identity[2].as_str().ok_or_else(invalid)?;
    let ordinal = identity[3].as_i64().ok_or_else(invalid)?;
    let len = conn
        .prepare_cached(MATCHED_BODY_BYTES)
        .and_then(|mut stmt| {
            stmt.query_row(params![id, session, mid, ordinal], |row| {
                crate::store::read_unsigned::<usize>(row, 0)
            })
            .optional()
        })
        .map_err(|error| error.to_string())?;
    match (sql, len) {
        (REKEY_CONTENT, Some(_)) => args[3]
            .as_str()
            .map(|text| Some(crate::cjk::cjk_split(text).len()))
            .ok_or_else(invalid),
        (_, len) => Ok(Some(len.unwrap_or(0))),
    }
}

/// An UNINDEXED value lives only in the content table: changing it cannot
/// change tokens, token counts or ranking. Validate the SQL declaration and
/// physical column layout before relying on FTS5's internal-content layout.
pub(crate) fn ordinal_update(conn: &Connection) -> rusqlite::Result<&'static str> {
    let schema: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='message_history_fts' AND type='table'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let reason = match schema.as_deref().and_then(internal_columns) {
        Some(columns) => {
            let names: Vec<String> = conn.prepare("SELECT name FROM pragma_table_info('message_history_fts_content') ORDER BY cid")?
                .query_map([], |row| row.get(0))?.collect::<Result<_,_>>()?;
            let expected = std::iter::once("id".to_owned())
                .chain((0..columns).map(|i| format!("c{i}")))
                .collect::<Vec<_>>();
            if names == expected {
                tracing::info!("ck-mc move-in: FTS ordinal path=content-rowid; validated internal UNINDEXED column and content layout");
                return Ok(CONTENT_UPDATE);
            }
            "content table layout differs"
        }
        None => "FTS declaration is not the supported internal UNINDEXED layout",
    };
    tracing::info!(%reason, "ck-mc move-in: FTS ordinal path=public-update");
    Ok(PUBLIC_UPDATE)
}

fn internal_columns(sql: &str) -> Option<usize> {
    let tokens = tokens(sql)?;
    if tokens.get(..3)? != ["create", "virtual", "table"] {
        return None;
    }
    let using = tokens.iter().position(|token| token == "using")?;
    if tokens.get(using + 1)? != "fts5" || tokens.get(using + 2)? != "(" {
        return None;
    }
    let end = tokens.iter().rposition(|token| token == ")")?;
    let mut columns = Vec::new();
    for field in tokens.get(using + 3..end)?.split(|token| token == ",") {
        if field.get(1).is_some_and(|token| token == "=") {
            if matches!(
                field.first()?.as_str(),
                "content" | "contentless_delete" | "contentless_unindexed"
            ) {
                return None;
            }
        } else {
            columns.push(field);
        }
    }
    if columns.get(1)? != &["message_ordinal", "unindexed"] {
        return None;
    }
    Some(columns.len())
}

/// SQLite's declaration is tokenized rather than substring-matched: quoted
/// option values, comments and quoted identifiers may contain punctuation.
fn tokens(sql: &str) -> Option<Vec<String>> {
    let chars = sql.chars().collect::<Vec<_>>();
    let mut at = 0;
    let mut result = Vec::new();
    while at < chars.len() {
        let ch = chars[at];
        if ch.is_whitespace() || ch == ';' {
            at += 1;
            continue;
        }
        if chars.get(at..at + 2) == Some(&['-', '-']) {
            while at < chars.len() && chars[at] != '\n' {
                at += 1;
            }
            continue;
        }
        if chars.get(at..at + 2) == Some(&['/', '*']) {
            at += 2;
            while at + 1 < chars.len() && chars[at..at + 2] != ['*', '/'] {
                at += 1;
            }
            if at + 1 == chars.len() {
                return None;
            }
            at += 2;
            continue;
        }
        if ['\'', '"', '`', '['].contains(&ch) {
            let close = if ch == '[' { ']' } else { ch };
            let mut word = String::new();
            at += 1;
            loop {
                let ch = *chars.get(at)?;
                at += 1;
                if ch == close {
                    if close != ']' && chars.get(at) == Some(&close) {
                        word.push(close);
                        at += 1;
                    } else {
                        break;
                    }
                } else {
                    word.push(ch);
                }
            }
            result.push(word.to_ascii_lowercase());
        } else if ch.is_alphanumeric() || ch == '_' {
            let start = at;
            while chars
                .get(at)
                .is_some_and(|ch| ch.is_alphanumeric() || *ch == '_')
            {
                at += 1;
            }
            result.push(
                chars[start..at]
                    .iter()
                    .collect::<String>()
                    .to_ascii_lowercase(),
            );
        } else {
            result.push(ch.to_string());
            at += 1;
        }
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_sizes_a_missing_known_fts_row_as_zero_without_hiding_errors() {
        use serde_json::json;

        let conn = crate::context_db::ContextDb::fresh_in_memory();
        let args = json!(["destination", 1, "new", 404, "source", "old", 1]);
        let args = args.as_array().unwrap();
        assert_eq!(
            replay_body_bytes(&conn, REKEY, args, PUBLIC_UPDATE).unwrap(),
            Some(0)
        );
        assert!(replay_body_bytes(&conn, REKEY, &args[..4], PUBLIC_UPDATE).is_err());
        conn.execute_batch("DROP TABLE message_history_fts")
            .unwrap();
        assert!(replay_body_bytes(&conn, REKEY, args, PUBLIC_UPDATE).is_err());
    }

    #[test]
    fn move_replay_body_size_reads_use_the_fts_rowid_constraint() {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        for (sql, bound) in [(BODY_BYTES_BY_ROWID, 1), (MATCHED_BODY_BYTES, 4)] {
            let plan: String = conn
                .query_row(
                    &format!("EXPLAIN QUERY PLAN {sql}"),
                    rusqlite::params_from_iter(std::iter::repeat_n(rusqlite::types::Null, bound)),
                    |row| row.get(3),
                )
                .unwrap();
            assert!(
                plan.contains("VIRTUAL TABLE INDEX") && plan.contains(":="),
                "{plan}"
            );
        }
    }

    #[test]
    fn only_internal_unindexed_ordinal_layout_is_accepted() {
        assert_eq!(internal_columns("CREATE VIRTUAL TABLE f USING fts5(session_id UNINDEXED, \"message_ordinal\" UNINDEXED, content, tokenize='porter unicode61')"),Some(3));
        for sql in [
            "CREATE TABLE f(session_id, message_ordinal UNINDEXED)",
            "CREATE VIRTUAL TABLE f USING fts4(session_id, message_ordinal UNINDEXED)",
            "CREATE VIRTUAL TABLE f USING fts5(session_id, message_ordinal)",
            "CREATE VIRTUAL TABLE f USING fts5(message_ordinal UNINDEXED, session_id)",
            "CREATE VIRTUAL TABLE f USING fts5(session_id, message_ordinal UNINDEXED, content='')",
            "CREATE VIRTUAL TABLE f USING fts5(session_id, message_ordinal UNINDEXED, content='source')",
            "CREATE VIRTUAL TABLE f USING fts5(session_id, message_ordinal UNINDEXED, contentless_delete=1)",
        ] { assert_eq!(internal_columns(sql),None,"{sql}"); }
    }
}
