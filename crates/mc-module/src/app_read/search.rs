use super::*;
use crate::search::messages::{self, AppPosition};
use crate::storage_name::{storage_of, StorageName};
use rusqlite::OptionalExtension;

const PAGE_SIZE: usize = 50;
const CHECKED_OWNERS: usize = 256;

/// A guarded writer cannot mix the rows of two runner harnesses that use
/// the same chat id. Remember checks that found no mixed rows, and forget
/// them when the chat's indexed rows are replaced or rebuilt.
#[derive(Default)]
pub(super) struct CheckedOwners {
    clean: std::collections::VecDeque<(StorageName, u64)>,
}

impl CheckedOwners {
    pub(super) fn forget(&mut self, session: &str) {
        self.clean
            .retain(|(name, _)| name.chat() != session && name.session() != session);
    }

    fn mixed(
        &mut self,
        conn: &Connection,
        name: &StorageName,
        rebuild: u64,
    ) -> rusqlite::Result<bool> {
        if let Some(position) = self.clean.iter().position(|(clean, _)| clean == name) {
            let checked = self.clean.remove(position).expect("located cached owner");
            if checked.1 == rebuild {
                self.clean.push_back(checked);
                return Ok(false);
            }
        }
        if messages::mixed_sources(conn, name)? {
            return Ok(true);
        }
        if self.clean.len() == CHECKED_OWNERS {
            self.clean.pop_front();
        }
        self.clean.push_back((name.clone(), rebuild));
        Ok(false)
    }
}

/// A store read that fails now can succeed on a retry, so it is never
/// `app_op_unavailable` (which tells apps this program has no search).
fn store_unavailable() -> Refusal {
    refuse(
        "store_unavailable",
        "The message search index could not be read.",
        causes::search_unreadable(),
    )
}

fn decode_position(payload: &str) -> Option<(AppPosition, usize)> {
    let mut fields = payload.split(',');
    let bm25 = f64::from_bits(u64::from_str_radix(fields.next()?, 16).ok()?);
    let ordinal = fields.next()?.parse().ok()?;
    let rowid = fields.next()?.parse().ok()?;
    let seen = fields.next()?.parse::<usize>().ok()?;
    (fields.next().is_none() && bm25.is_finite() && ordinal >= 0 && seen < usize::MAX - PAGE_SIZE)
        .then_some((
            AppPosition {
                bm25,
                ordinal,
                rowid,
            },
            seen,
        ))
}

impl Replica {
    pub(super) fn search(&mut self, p: &Map<String, Value>) -> Result<Value, Refusal> {
        let query = string(p, "query")?;
        let scope = object(p.get("scope").unwrap_or(&Value::Null), &["session"])?;
        let key = session(scope.get("session").unwrap_or(&Value::Null))?;
        self.identity(&key)?;
        self.ensure_loaded(&key)?;
        self.retry_summaries(&key);
        let snapshot = self.locate(&key)?;
        if let Some(sources) = p.get("sources") {
            if sources != &json!(["message"]) {
                return Err(invalid("sources"));
            }
        }
        // The shared raw index predates runner-qualified identities. Do not
        // expose another harness's rows when host ids collide in that index.
        if self
            .snapshots
            .keys()
            .chain(self.cache.checkpoints.iter())
            .any(|other| other.session == key.session && other != &key)
        {
            return Err(refuse(
                "session_ambiguous",
                "The message index has an ambiguous session id.",
                causes::chat_not_unique(),
            ));
        }
        let conn = self.context.as_ref().ok_or_else(store_unavailable)?;
        let tx = conn
            .unchecked_transaction()
            .map_err(|_| store_unavailable())?;
        let read_harness =
            || messages::index_owner(&tx, &key.session).map_err(|_| store_unavailable());
        // Pin the page's SQLite snapshot and coverage generation together.
        let mut coverage = self.message_coverage.borrow_mut();
        let indexed_harness = if let Some(index) = &self.message_index {
            let (generation, harness) = index.snapshot(read_harness);
            let harness = harness?;
            coverage.for_snapshot(generation);
            harness
        } else {
            read_harness()?
        };
        let conn = &*tx;
        // The rows can carry an earlier name of this chat. A name the chat
        // left has none.
        let name = storage_of(conn, &key.harness, &key.session).map_err(|_| store_unavailable())?;
        if let Some(name) = &name {
            if messages::other_owner(conn, &key.harness, name, indexed_harness.as_deref())
                .map_err(|_| store_unavailable())?
            {
                return Err(error(
                    "session_ambiguous",
                    "The message index belongs to another harness.",
                ));
            }
        }
        let mixed = match &name {
            Some(name) => self
                .search_owners
                .borrow_mut()
                .mixed(
                    conn,
                    name,
                    self.message_index
                        .as_ref()
                        .map_or(0, |index| index.rebuild_epoch(name.id())),
                )
                .map_err(|_| store_unavailable())?,
            None => false,
        };
        if mixed {
            return Err(error(
                "session_ambiguous",
                "The message index contains another harness's rows.",
            ));
        }
        let identity = summaries::search_identity(conn, &key, query, snapshot.newest)
            .map_err(|_| store_unavailable())?;
        let (after, seen) = match p.get("cursor").filter(|v| !v.is_null()) {
            None => (None, 0),
            Some(value) => {
                let value = value.as_str().ok_or_else(|| invalid("cursor"))?;
                let (stamp, payload) = value.rsplit_once(':').ok_or_else(|| invalid("cursor"))?;
                let restart = || error("cursor_invalid", "Search changed; restart the search.");
                if stamp != identity {
                    return Err(restart());
                }
                // A cursor from an older build can match the identity but use an offset.
                let (position, seen) = decode_position(payload).ok_or_else(restart)?;
                (Some(position), seen)
            }
        };
        // The app can show legacy rows even if the index has no record of
        // progress for this session. Narrow the search to the session's rows
        // through the rowid map only when the map is known to hold every row
        // of the session; otherwise search unscreened.
        let hits = match &name {
            Some(name) => {
                let reach = messages::screened_reach(conn, &mut coverage, name.id());
                messages::app_page_with_reach(
                    conn,
                    name.id(),
                    query,
                    after,
                    seen,
                    PAGE_SIZE + 1,
                    &reach,
                )
                .map_err(|_| store_unavailable())?
            }
            None => Vec::new(),
        };
        // Continue after the last returned hit at its rank in the next page's
        // snapshot. Keep its saved rank for when that hit no longer matches.
        let next_cursor = (hits.len() > PAGE_SIZE).then(|| {
            let (_, position) = hits[PAGE_SIZE - 1];
            format!(
                "{identity}:{:016x},{},{},{}",
                position.bm25.to_bits(),
                position.ordinal,
                position.rowid,
                seen + PAGE_SIZE
            )
        });
        let hits: Vec<Value> = hits
            .into_iter()
            .take(PAGE_SIZE)
            .map(|(hit, _)| {
                let at_ms: Option<i64> = conn.query_row("SELECT message_time_ms FROM message_fts_rowid_map WHERE session_id=?1 AND message_ordinal=?2", params![name.as_ref().map(|name| name.id()), hit.number], |row| row.get(0)).optional().map_err(|_| store_unavailable())?.flatten();
                let compartment = snapshot.compartments.iter().find(|c| c.first_message_ordinal <= hit.number && c.last_message_ordinal >= hit.number);
                Ok(json!({"session":key, "message_id":hit.message_id, "role":hit.role, "at_ms":at_ms, "snippet":hit.content, "match_ranges":match_ranges(&hit.content, query), "source":"message", "ordinal":hit.number, "score":hit.score, "compartment_id":compartment.map(|c| c.id()), "agent_id":null, "agent_resolution":"client", "project":null, "project_source":null, "ref":null}))
            })
            .collect::<Result<_, Refusal>>()?;
        let mut fields = json!({"next_cursor":next_cursor, "hits":hits, "complete":true, "agent_resolution":"client", "diagnostics":{"omitted_sessions":0, "project_resolution":{"status":"ok"}}, "source_status":{"message":"ok"}});
        envelope("context.search", &mut fields);
        Ok(fields)
    }
}

pub(super) fn match_ranges(text: &str, query: &str) -> Vec<[usize; 2]> {
    let terms: Vec<String> = query.split_whitespace().map(regex::escape).collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let Ok(pattern) = regex::RegexBuilder::new(&terms.join("|"))
        .case_insensitive(true)
        .build()
    else {
        return Vec::new();
    };
    pattern
        .find_iter(text)
        .map(|m| [m.start(), m.end()])
        .collect()
}
