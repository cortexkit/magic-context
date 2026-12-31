//! Where the scan over a project's summaries stands, newest first.
//!
//! A lap looks at every summary of the project's chats once, from the highest
//! id down. Rounds end on a budget, and new summaries arrive in between and
//! go first, so what a lap has looked at is not one stretch of ids but a few.
//! The next summary is always the highest one outside of them. That gives the
//! newest summaries first, then the way down from where the last round
//! stopped, with nothing left out in between.

use super::*;
use serde_json::{json, Value};

/// The most stretches kept. A round that can't finish the new summaries leaves
/// one more. Past this number the lowest is dropped, and its summaries are
/// looked at again, which costs no request where their vectors are current.
const STRETCHES: usize = 32;

fn key(project: &str) -> String {
    // In the family of the older position, so that a build that knows only
    // that one doesn't count this key as unknown.
    format!("{}newest:{project}", older_key(""))
}

/// Where builds before 1.0.0-beta.1 keep their position: one number, up to
/// which every summary was looked at. It says nothing about a scan from the
/// other end, so it isn't read. A new lap costs no request where the vectors
/// are current, and an older build without its number does the same.
fn older_key(project: &str) -> String {
    format!("ck_mc_chunk_cursor:{project}")
}

/// What the lap going on, or the last one, has looked at.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(super) struct Position {
    /// The first and last id of each stretch, the highest stretch first.
    looked: Vec<(i64, i64)>,
    /// The chats the stretches speak for, each as a short digest. The
    /// summaries of any other chat were not looked at, wherever their ids lie.
    chats: BTreeSet<String>,
}

fn digest((harness, session): &(String, String)) -> String {
    let name = json!([harness, session]).to_string();
    format!("{:x}", Sha256::digest(name))[..12].to_owned()
}

impl Position {
    /// The position stored for this project, or a new one when it was made
    /// for another model, whose vectors say nothing about this one's.
    pub(super) fn read(conn: &Connection, project: &str, model: &str) -> rusqlite::Result<Self> {
        Ok(stored(conn, project)?
            .filter(|(made_for, _)| made_for == model)
            .map(|(_, position)| position)
            .unwrap_or_default())
    }

    pub(super) fn store(
        &self,
        conn: &Connection,
        project: &str,
        model: &str,
    ) -> rusqlite::Result<()> {
        let value = json!({"model": model, "looked": self.looked, "chats": self.chats});
        conn.execute(
            "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key(project), value.to_string()],
        )?;
        conn.execute(
            "DELETE FROM schema_migrations_meta WHERE key = ?1",
            [older_key(project)],
        )?;
        Ok(())
    }

    pub(super) fn is_new(&self) -> bool {
        self.looked.is_empty()
    }

    pub(super) fn contains(&self, id: i64) -> bool {
        self.looked
            .iter()
            .any(|&(low, high)| (low..=high).contains(&id))
    }

    /// A new lap over the summaries of `scope`.
    pub(super) fn start(&mut self, scope: &[(String, String)]) {
        self.looked.clear();
        self.chats = scope.iter().map(digest).collect();
    }

    /// The chats of `scope` the position doesn't speak for yet; from now on
    /// it does.
    pub(super) fn join(&mut self, scope: &[(String, String)]) -> Vec<(String, String)> {
        scope
            .iter()
            .filter(|chat| self.chats.insert(digest(chat)))
            .cloned()
            .collect()
    }

    /// `id` was looked at. Every summary above it was before, since the scan
    /// goes down from the top.
    pub(super) fn look(&mut self, id: i64) {
        if self.contains(id) {
            return;
        }
        let above = self.looked.partition_point(|&(low, _)| low > id);
        let high = match above {
            0 => id,
            _ => self.looked[0].1,
        };
        self.looked.splice(..above, [(id, high)]);
        self.looked.truncate(STRETCHES);
    }

    /// The lap is over: nothing is left outside of the stretches but what
    /// comes later.
    pub(super) fn finish(&mut self) {
        if let Some(&(_, high)) = self.looked.first() {
            self.looked = vec![(0, high)];
        }
    }

    /// The ids outside of the stretches, as the bounds below and above each
    /// gap, which belong to the stretches.
    pub(super) fn gaps(&self) -> Vec<(i64, i64)> {
        let mut gaps = Vec::with_capacity(self.looked.len() + 1);
        let mut top = i64::MAX;
        for &(low, high) in &self.looked {
            gaps.push((high, top));
            top = low;
        }
        if top > 0 {
            gaps.push((0, top));
        }
        gaps
    }

    /// What both positions have looked at, for the chats of both.
    fn shared(&self, other: &Self) -> Self {
        let mut looked: Vec<(i64, i64)> = self
            .looked
            .iter()
            .flat_map(|&(low, high)| {
                other
                    .looked
                    .iter()
                    .map(move |&(from, to)| (low.max(from), high.min(to)))
            })
            .filter(|(low, high)| low <= high)
            .collect();
        looked.sort_unstable_by(|a, b| b.cmp(a));
        Self {
            looked,
            chats: self.chats.union(&other.chats).cloned().collect(),
        }
    }
}

/// The stored position and the model it was made for. A value that can't be
/// read counts as none.
fn stored(conn: &Connection, project: &str) -> rusqlite::Result<Option<(String, Position)>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [key(project)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.and_then(|value| {
        let value: Value = serde_json::from_str(&value).ok()?;
        let looked: Vec<(i64, i64)> = serde_json::from_value(value["looked"].clone()).ok()?;
        let chats = serde_json::from_value(value["chats"].clone()).ok()?;
        let model = value["model"].as_str()?.to_owned();
        Some((model, Position { looked, chats }))
    }))
}

/// Move the scan position after the project's chunk rows have reached the
/// target. With a position on both sides, only what both have looked at counts
/// as looked at, so no summary of either is passed over; looking again at one
/// whose vectors are current sends nothing. Positions made for different
/// models have nothing in common, and the target starts a new lap.
pub fn move_chunk_cursor(conn: &Connection, from: &str, to: &str) -> rusqlite::Result<()> {
    let forget = |key: String| {
        conn.execute("DELETE FROM schema_migrations_meta WHERE key = ?1", [key])
            .map(drop)
    };
    if let Some((model, moved)) = stored(conn, from)? {
        match stored(conn, to)? {
            None => moved.store(conn, to, &model)?,
            Some((other, there)) if other == model => {
                moved.shared(&there).store(conn, to, &model)?;
            }
            Some(_) => forget(key(to))?,
        }
        forget(key(from))?;
    }
    forget(older_key(from))
}

#[cfg(test)]
mod tests;
