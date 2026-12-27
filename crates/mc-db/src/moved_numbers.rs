//! What memory and note numbers meant to a chat before it moved here.
//!
//! Every computer numbers its memories and notes itself, and the model works
//! with these numbers. A chat that moves brings the old ones along, in its
//! transcript and in the history head the runner still shows, but here the
//! same number can be another memory. So a move carries what each number
//! meant ([`carried`]), the install keeps what can still be mixed up, and the
//! tools ask here before they act on a number.
//!
//! The chat's row in [`TABLE`] holds two JSON lists of pairs:
//! - `memories`, `[number, meaning]`: the memory's global id, null for a
//!   memory the move could not name, or `local:<row number>` for a memory a
//!   restore found here. A global id is looked up at each use, so a memory
//!   that arrives after the chat works from then on.
//! - `notes`, `[number, note id here]`: null for a note the move left behind.
//!
//! One number can have several pairs, one per computer the chat came from. A
//! pair goes once the chat has been shown what its number means here
//! ([`shown`]), because the newest text the model read about a number is the
//! one it means. A chat with no pair left has no row, like one that never
//! moved, and costs one lookup per call.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension};

use crate::context_db::NoteScope;
use crate::memory_profile::visibility::Reader;
use crate::memory_writes::{get_agent_memory, MemoryRow, Writer};

pub(crate) use crate::context_migrations::moved_numbers_122::TABLE;

/// The first store version with [`TABLE`]. A snapshot of an older store
/// carries no numbers.
pub(crate) const SINCE: i64 = crate::context_migrations::moved_numbers_122::VERSION;

/// Whose memories a chat can name, as far as `mc.db` doesn't say.
#[derive(Clone, Debug, Default)]
pub struct Owners {
    /// The project of the chat's memory context. The project link in `mc.db`
    /// is written with the first summary, so a young chat has none.
    pub project: Option<String>,
    pub workspace: Workspace,
}

#[derive(Clone, Debug, Default)]
pub enum Workspace {
    Known(Option<String>),
    /// Nothing says which: the memories of every workspace are carried. A
    /// number that turns out to be ambiguous is asked about, never guessed.
    #[default]
    Unknown,
}

/// The old numbers of one chat.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Numbers {
    memories: Vec<(i64, Option<String>)>,
    notes: Vec<(i64, Option<i64>)>,
}

// Store ids are lowercase hexadecimal; a shared memory's id starts with
// its store id. The colon separates this local-only meaning from that space.
const LOCAL: &str = "local:";

enum MemoryName<'a> {
    Global(&'a str),
    Local(i64),
    Unknown,
}

impl<'a> From<Option<&'a str>> for MemoryName<'a> {
    fn from(value: Option<&'a str>) -> Self {
        match value {
            None => Self::Unknown,
            Some(id) => match id.strip_prefix(LOCAL).and_then(|id| id.parse().ok()) {
                Some(id) => Self::Local(id),
                None => Self::Global(id),
            },
        }
    }
}

fn restored_name(id: i64, global: Option<String>) -> String {
    global.unwrap_or_else(|| format!("{LOCAL}{id}"))
}

fn malformed(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}

fn json<T: serde::Serialize>(pairs: &T) -> String {
    serde_json::to_string(pairs).expect("pairs serialize")
}

/// The chat's old numbers, or `None` when every number means what it says.
pub(crate) fn load(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Option<Numbers>> {
    let stored: Option<(String, String)> = conn
        .prepare_cached(
            "SELECT memories, notes FROM session_moved_numbers
              WHERE session_id = ?1 AND harness = ?2",
        )?
        .query_row([session, harness], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    stored
        .map(|(memories, notes)| {
            Ok(Numbers {
                memories: serde_json::from_str(&memories).map_err(malformed)?,
                notes: serde_json::from_str(&notes).map_err(malformed)?,
            })
        })
        .transpose()
}

/// Forget what `memories` and `notes` meant before the chat moved here,
/// because it is being shown what they mean here. Everything that puts a
/// number with its text in front of the model calls this, and only for texts
/// that were not cut off: a pair too many makes the chat ask once more, a pair
/// too few lets it change the wrong memory.
pub(crate) fn shown(
    conn: &Connection,
    harness: &str,
    session: &str,
    memories: &[i64],
    notes: &[i64],
) -> rusqlite::Result<()> {
    if memories.is_empty() && notes.is_empty() {
        return Ok(());
    }
    // Look before writing, so a read never waits for the store's write lock
    // unless it has something to forget.
    let Some(old) = load(conn, harness, session)? else {
        return Ok(());
    };
    if !(old
        .memories
        .iter()
        .any(|(number, _)| memories.contains(number))
        || old.notes.iter().any(|(number, _)| notes.contains(number)))
    {
        return Ok(());
    }
    // One statement reads and writes the lists, so two calls that forget
    // different numbers at once both count.
    conn.execute(
        "UPDATE session_moved_numbers SET
             memories = (SELECT json_group_array(json(value)) FROM json_each(memories)
                          WHERE json_extract(value, '$[0]') NOT IN (SELECT value FROM json_each(?3))),
             notes = (SELECT json_group_array(json(value)) FROM json_each(notes)
                       WHERE json_extract(value, '$[0]') NOT IN (SELECT value FROM json_each(?4)))
          WHERE session_id = ?1 AND harness = ?2",
        params![session, harness, json(&memories), json(&notes)],
    )?;
    conn.execute(DELETE_EMPTY, [session, harness])?;
    Ok(())
}

/// [`shown`] after an answer is settled. The answer stands whatever happens
/// here: a pair that stays only makes the chat ask once more.
pub(crate) fn shown_in_answer(
    conn: &Connection,
    harness: &str,
    session: &str,
    memories: &[i64],
    notes: &[i64],
) {
    if let Err(error) = shown(conn, harness, session, memories, notes) {
        tracing::warn!(
            %session,
            %error,
            "ck-mc: session: could not forget old memory numbers of a moved chat; it may be asked about them again"
        );
    }
}

/// Delete a chat's row once it holds no pair, on `?1` (session id) and `?2`
/// (harness).
pub(crate) const DELETE_EMPTY: &str = "DELETE FROM session_moved_numbers
      WHERE session_id = ?1 AND harness = ?2 AND memories = '[]' AND notes = '[]'";

/// The id this store's unsent memories will be shared under: the store id
/// they are formed with. `None` for a store that never joined the user's
/// other computers, whose id can still be another store's too.
fn joined_store(conn: &Connection) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT store_id FROM replica_state WHERE id = 1 AND box_id IS NOT NULL",
        [],
        |row| row.get(0),
    )
    .optional()
}

fn future_global_id(store: &str, number: i64) -> String {
    crate::memory_writes::replica_ids::global_id(store, "memory", number)
}

/// What a move carries for the chat: its `memories` and `notes` lists, or
/// `None` when it can name nothing.
///
/// The memories are those of the chat's project, workspace and agent and the
/// person's own, whatever their status, each with its number here, and with
/// them the old numbers the chat still has from an earlier move. A memory
/// that was not sent yet carries the global id it will get. A note is
/// carried as its position among the notes the move takes, since the
/// receiver gives each a new number. The project's smart notes stay here.
pub(crate) fn carried(
    conn: &Connection,
    harness: &str,
    session: &str,
    owners: &Owners,
) -> rusqlite::Result<Option<(String, String)>> {
    let mut projects: BTreeSet<String> = conn
        .prepare(
            "SELECT project_path FROM session_projects WHERE session_id = ?1 AND harness = ?2",
        )?
        .query_map([session, harness], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    projects.extend(owners.project.clone());
    let agent: Option<String> = if projects.is_empty() {
        conn.query_row(
            "SELECT agent_id FROM session_agent WHERE session = ?1 AND harness = ?2 LIMIT 1",
            [session, harness],
            |row| row.get(0),
        )
        .optional()?
    } else {
        None
    };
    let (any_workspace, workspace) = match &owners.workspace {
        Workspace::Known(workspace) => (false, workspace.as_deref()),
        Workspace::Unknown => (true, None),
    };
    let projects = json(&projects);
    let old = load(conn, harness, session)?.unwrap_or_default();

    let store = joined_store(conn)?;
    let mut memories = BTreeSet::new();
    for (number, name) in old.memories {
        let name = match MemoryName::from(name.as_deref()) {
            MemoryName::Local(id) => conn
                .prepare_cached("SELECT global_id FROM memories WHERE id = ?1")?
                .query_row([id], |row| row.get::<_, Option<String>>(0))
                .optional()?
                .flatten(),
            _ => name,
        };
        memories.insert((number, name));
    }
    let mut live = conn.prepare(
        "SELECT id, global_id FROM memories
          WHERE (level = 'project' AND owner_id IN (SELECT value FROM json_each(?1)))
             OR (level = 'workspace' AND (?2 OR owner_id = ?3))
             OR (level = 'agent' AND owner_id = ?4)
             OR (level = 'global' AND owner_id = 'self')",
    )?;
    let mut rows = live.query(params![projects, any_workspace, workspace, agent])?;
    while let Some(row) = rows.next()? {
        let number: i64 = row.get(0)?;
        let global: Option<String> = row.get(1)?;
        memories.insert((
            number,
            global.or_else(|| Some(future_global_id(store.as_deref()?, number))),
        ));
    }

    let own: Vec<i64> = conn
        .prepare(
            "SELECT id FROM notes WHERE type = 'session' AND session_id = ?1 AND harness = ?2
              ORDER BY rowid",
        )?
        .query_map([session, harness], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let position = |note: i64| own.iter().position(|own| *own == note);
    let mut notes: BTreeSet<(i64, Option<usize>)> = old
        .notes
        .into_iter()
        .map(|(number, note)| (number, note.and_then(position)))
        .collect();
    notes.extend(own.iter().enumerate().map(|(at, note)| (*note, Some(at))));
    let mut smart = conn.prepare(
        "SELECT id FROM notes
          WHERE type = 'smart' AND project_path IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = smart.query([&projects])?;
    while let Some(row) = rows.next()? {
        notes.insert((row.get(0)?, None));
    }

    if memories.is_empty() && notes.is_empty() {
        return Ok(None);
    }
    Ok(Some((json(&memories), json(&notes))))
}

/// Check the lists of a snapshot whose body holds `notes` notes.
pub(crate) fn check_carried(
    memories: Option<&str>,
    positions: Option<&str>,
    notes: usize,
) -> Result<(), String> {
    let (Some(memories), Some(positions)) = (memories, positions) else {
        return Err("a list is missing".into());
    };
    let memories: Vec<(i64, Option<String>)> =
        serde_json::from_str(memories).map_err(|error| error.to_string())?;
    let positions: Vec<(i64, Option<usize>)> =
        serde_json::from_str(positions).map_err(|error| error.to_string())?;
    if memories.iter().any(|(number, _)| *number < 1)
        || positions.iter().any(|(number, _)| *number < 1)
    {
        return Err("a number is not positive".into());
    }
    if positions
        .iter()
        .any(|(_, at)| at.is_some_and(|at| at >= notes))
    {
        return Err("a note is named that the snapshot doesn't hold".into());
    }
    Ok(())
}

/// The carried `memories` without the pairs whose number means the same
/// memory in this store.
pub(crate) fn unclear_here(conn: &Connection, memories: &str) -> rusqlite::Result<String> {
    let mut left: Vec<(i64, Option<String>)> = serde_json::from_str(memories).map_err(malformed)?;
    let store = joined_store(conn)?;
    let mut failed = None;
    left.retain(|(number, global)| {
        let Some(global) = global else { return true };
        match memory_here(conn, store.as_deref(), *number, global) {
            Ok(here) => here != Some(*number),
            Err(error) => {
                failed.get_or_insert(error);
                true
            }
        }
    });
    failed.map_or_else(|| Ok(json(&left)), Err)
}

/// Turns the carried `notes`, bound to the first `?`, into pairs with the
/// numbers the installed notes got, on `?` (session id) and `?` (harness).
/// Runs once the chat's notes are installed, in the order they were carried.
pub(crate) const INSTALL_NOTES: &str =
    "(SELECT json_group_array(json_array(was.number, here.id)) FROM
     (SELECT json_extract(value, '$[0]') AS number, json_extract(value, '$[1]') AS position
        FROM json_each(?)) was
     LEFT JOIN (SELECT id, ROW_NUMBER() OVER (ORDER BY rowid) - 1 AS position FROM notes
                 WHERE type = 'session' AND session_id = ? AND harness = ?) here
            ON here.position = was.position
     WHERE here.id IS NULL OR here.id <> was.number)";

/// The local row of the memory that was `number` where the chat came from.
fn memory_here(
    conn: &Connection,
    store: Option<&str>,
    number: i64,
    global: &str,
) -> rusqlite::Result<Option<i64>> {
    if let MemoryName::Local(id) = MemoryName::from(Some(global)) {
        return conn
            .prepare_cached("SELECT id FROM memories WHERE id = ?1")?
            .query_row([id], |row| row.get(0))
            .optional();
    }
    let row = conn
        .prepare_cached("SELECT id FROM memories WHERE global_id = ?1")?
        .query_row([global], |row| row.get(0))
        .optional()?;
    if row.is_some() || store.is_none_or(|store| future_global_id(store, number) != global) {
        return Ok(row);
    }
    // The chat is back where the memory was never sent from. A store id is
    // renewed when the store may be a copy or a restored backup, so an id
    // formed under an earlier one doesn't get here.
    conn.prepare_cached("SELECT id FROM memories WHERE id = ?1 AND global_id IS NULL")?
        .query_row([number], |row| row.get(0))
        .optional()
}

/// Keep meanings for the same runner, whose already-applied view still has
/// the old numbers. Use local identity only for a row this restore kept.
pub(crate) fn restore(
    conn: &Connection,
    source: &Connection,
    harness: &str,
    session: &str,
    memories: &BTreeMap<i64, i64>,
    project_notes: &BTreeMap<i64, i64>,
    projects: &BTreeSet<String>,
) -> rusqlite::Result<()> {
    let old = load(source, harness, session)?.unwrap_or_default();
    let store = joined_store(source)?;
    let mut names = BTreeSet::new();
    let mut global = conn.prepare_cached("SELECT global_id FROM memories WHERE id = ?1")?;
    let mut name = |id| -> rusqlite::Result<Option<String>> {
        memories
            .get(&id)
            .map(|local| {
                let global = global.query_row([local], |row| row.get::<_, Option<String>>(0))?;
                Ok(restored_name(*local, global))
            })
            .transpose()
    };
    for (number, meaning) in old.memories {
        let id = match MemoryName::from(meaning.as_deref()) {
            MemoryName::Local(id) => Some(id),
            MemoryName::Global(global) => memory_here(source, store.as_deref(), number, global)?,
            MemoryName::Unknown => None,
        };
        let meaning = match id {
            Some(id) => name(id)?,
            None => meaning,
        };
        names.insert((number, meaning));
    }
    let mut projects_on_disk = source.prepare_cached(
        "SELECT project_path FROM session_projects WHERE session_id = ?1 AND harness = ?2",
    )?;
    let projects = projects_on_disk
        .query_map([session, harness], |row| row.get::<_, String>(0))?
        .chain(projects.iter().map(|project| Ok(project.to_owned())))
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let projects = json(&projects);
    let mut visible = source.prepare_cached(
        "SELECT id FROM memories
          WHERE (level = 'project' AND owner_id IN (SELECT value FROM json_each(?3)))
             OR level = 'workspace'
             OR (level = 'agent' AND owner_id IN (SELECT agent_id FROM session_agent WHERE session = ?1 AND harness = ?2))
             OR (level = 'global' AND owner_id = 'self')",
    )?;
    for id in visible.query_map(params![session, harness, projects], |row| row.get(0))? {
        let id: i64 = id?;
        if memories.get(&id) != Some(&id) {
            names.insert((id, name(id)?));
        }
    }
    let notes_of = |conn: &Connection| {
        conn.prepare_cached("SELECT id FROM notes WHERE type = 'session' AND session_id = ?1 AND harness = ?2 ORDER BY rowid")?
            .query_map([session, harness], |row| row.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()
    };
    let session_notes: BTreeMap<_, _> =
        notes_of(source)?.into_iter().zip(notes_of(conn)?).collect();
    let mut notes: BTreeSet<_> = old
        .notes
        .into_iter()
        .map(|(number, was)| {
            let here = was
                .and_then(|id| session_notes.get(&id).or_else(|| project_notes.get(&id)))
                .copied();
            (number, here)
        })
        .collect();
    notes.extend(
        session_notes
            .into_iter()
            .filter(|(old, here)| old != here)
            .map(|(old, here)| (old, Some(here))),
    );
    let mut smart = source.prepare_cached("SELECT id FROM notes WHERE type = 'smart' AND project_path IN (SELECT value FROM json_each(?1))")?;
    for id in smart.query_map([projects], |row| row.get::<_, i64>(0))? {
        let id = id?;
        let here = project_notes.get(&id).copied();
        if here != Some(id) {
            notes.insert((id, here));
        }
    }
    if !names.is_empty() || !notes.is_empty() {
        conn.execute(
            "INSERT INTO session_moved_numbers (session_id, harness, memories, notes) VALUES (?1, ?2, ?3, ?4)",
            params![session, harness, json(&names), json(&notes)],
        )?;
    }
    Ok(())
}

/// One old meaning of a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Meaning {
    /// The row with this number here.
    Here(i64),
    /// A row that isn't here.
    Absent,
    /// A row nothing here can tell from any other: it was never shared.
    Unnamed,
}

fn memory_meanings(
    conn: &Connection,
    old: &Numbers,
    number: i64,
) -> rusqlite::Result<BTreeSet<Meaning>> {
    let mut store = None;
    let mut meanings = BTreeSet::new();
    for (_, global) in old.memories.iter().filter(|(old, _)| *old == number) {
        let Some(global) = global else {
            meanings.insert(Meaning::Unnamed);
            continue;
        };
        if store.is_none() {
            store = Some(joined_store(conn)?);
        }
        let store = store.as_ref().and_then(Option::as_deref);
        let here = memory_here(conn, store, number, global)?;
        meanings.insert(here.map_or(Meaning::Absent, Meaning::Here));
    }
    Ok(meanings)
}

/// The numbers a query of bare memory numbers may mean, each as its number
/// here, with a sentence for every one that had another meaning. `known`
/// says which rows the search can show.
pub(crate) fn searched(
    conn: &Connection,
    old: &Numbers,
    ids: &[i64],
    known: impl Fn(&[i64]) -> BTreeSet<i64>,
) -> rusqlite::Result<(Vec<i64>, Vec<String>)> {
    let mut named = Vec::new();
    let mut sentences = Vec::new();
    for id in ids {
        let meanings = memory_meanings(conn, old, *id)?;
        let mut rows = vec![*id];
        rows.extend(meanings.iter().filter_map(|meaning| match meaning {
            Meaning::Here(row) if row != id => Some(*row),
            _ => None,
        }));
        let known = known(&rows);
        let subject = |row: i64| Ok(known.contains(&row).then(|| Subject::of(row, None)));
        let (_, sentence) = read(MEMORY, *id, judge(MEMORY, *id, &meanings, subject, false)?);
        sentences.extend(sentence);
        for row in rows {
            if !named.contains(&row) {
                named.push(row);
            }
        }
    }
    Ok((named, sentences))
}

/// What the sentences call a row.
#[derive(Clone, Copy)]
pub(crate) struct Noun {
    one: &'static str,
    several: &'static str,
}

pub(crate) const MEMORY: Noun = Noun {
    one: "memory",
    several: "memories",
};
pub(crate) const NOTE: Noun = Noun {
    one: "note",
    several: "notes",
};

/// A row the chat may name, as a sentence shows it: with its text where the
/// model has to choose by it.
struct Subject {
    number: i64,
    text: Option<String>,
}

impl Subject {
    fn of(number: i64, content: Option<&String>) -> Self {
        Self {
            number,
            text: content.map(|content| preview(content)),
        }
    }

    /// The row as the one a number has here.
    fn here(&self, noun: Noun) -> String {
        match &self.text {
            Some(text) => format!("'{text}'"),
            None => format!("{} {}", noun.one, self.number),
        }
    }

    /// The row as an old meaning, by the number it has here.
    fn before(&self, noun: Noun) -> String {
        let text = self
            .text
            .as_ref()
            .map_or_else(String::new, |text| format!(": '{text}'"));
        format!(
            "the {} that has number {} here{text}",
            noun.one, self.number
        )
    }
}

enum Verdict {
    Is(i64),
    Unclear(Unclear),
}

struct Unclear {
    sentence: String,
    /// The numbers the sentence gives with what they mean here.
    shown: Vec<i64>,
}

/// What `number` means to the chat, given its old `meanings`. `subject` gives
/// a row the chat may name. `another` says that the row with this number here
/// can't be the one an absent old meaning names.
fn judge(
    noun: Noun,
    number: i64,
    meanings: &BTreeSet<Meaning>,
    subject: impl Fn(i64) -> rusqlite::Result<Option<Subject>>,
    another: bool,
) -> rusqlite::Result<Verdict> {
    let here = subject(number)?;
    let (mut before, mut absent, mut unnamed) = (Vec::new(), false, false);
    for meaning in meanings {
        match meaning {
            Meaning::Here(row) if *row == number => {}
            Meaning::Here(row) => match subject(*row)? {
                Some(row) => before.push(row),
                // A row the chat may not see: say no more than for one that
                // nothing is known of.
                None => unnamed = true,
            },
            Meaning::Absent => absent = true,
            Meaning::Unnamed => unnamed = true,
        }
    }
    let unknown = absent || unnamed;
    match (&here, before.as_slice(), unknown) {
        (_, [], false) => return Ok(Verdict::Is(number)),
        (None, [only], false) => return Ok(Verdict::Is(only.number)),
        _ => {}
    }
    let (one, several) = (noun.one, noun.several);
    let mut old: Vec<String> = before.iter().map(|row| row.before(noun)).collect();
    if unknown && !old.is_empty() {
        old.push(format!("a {one} that isn't known here"));
    }
    let count = if old.len() == 1 { "two" } else { "several" };
    let old = old.join("; or ");
    let sentence = match &here {
        Some(here) if !old.is_empty() => format!(
            "{number} means {count} {several} in this chat: on this computer it is {}; before the move it was {old}.",
            here.here(noun)
        ),
        Some(here) if !unnamed && another => format!(
            "{number} means two {several} in this chat: on this computer it is {}; before the move it was a {one} that isn't on this computer.",
            here.here(noun)
        ),
        Some(here) => format!(
            "{number} is a number from before this chat moved to this computer. Here it is {}.",
            here.here(noun)
        ),
        None if !old.is_empty() => format!(
            "{number} meant several {several} before this chat moved to this computer: {old}."
        ),
        None if !unnamed => format!("{number} was a {one} of the other computer and isn't here."),
        None => format!(
            "{number} is a number from before this chat moved to this computer, and no {one} here goes by it."
        ),
    };
    Ok(Verdict::Unclear(Unclear {
        sentence,
        shown: here.iter().chain(&before).map(|row| row.number).collect(),
    }))
}

/// The numbers of a call, each as the row it means here.
#[derive(Debug, Default)]
pub(crate) struct Resolved {
    /// In the order of the call, each row once.
    pub ids: Vec<i64>,
    /// The numbers that mean a row with another number here.
    pub renamed: Vec<(i64, i64)>,
    /// Whether the chat has old numbers at all.
    pub moved: bool,
}

impl Resolved {
    /// The numbers of a chat that has no old ones.
    pub(crate) fn as_named(ids: Vec<i64>) -> Self {
        Self {
            ids,
            ..Self::default()
        }
    }
}

/// Why a call can't go on: a number in it means more than one thing.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub text: String,
    /// The numbers the text explains. The caller forgets their old meaning
    /// ([`shown`]), so the next call with one of them goes through.
    pub shown: Vec<i64>,
}

pub(crate) type Outcome = rusqlite::Result<Result<Resolved, Refusal>>;

/// The most numbers one refusal explains.
const EXPLAINED: usize = 100;

fn resolve(ids: &[i64], mut verdict: impl FnMut(i64) -> rusqlite::Result<Verdict>) -> Outcome {
    let mut resolved = Resolved {
        moved: true,
        ..Resolved::default()
    };
    let mut unclear: Vec<Unclear> = Vec::new();
    for id in ids {
        match verdict(*id)? {
            Verdict::Is(row) => {
                if row != *id && !resolved.renamed.contains(&(*id, row)) {
                    resolved.renamed.push((*id, row));
                }
                if !resolved.ids.contains(&row) {
                    resolved.ids.push(row);
                }
            }
            Verdict::Unclear(one) => {
                if !unclear.iter().any(|known| known.sentence == one.sentence) {
                    unclear.push(one);
                }
            }
        }
    }
    if unclear.is_empty() {
        return Ok(Ok(resolved));
    }
    // A number counts as explained once its text was in an answer, so an
    // answer must never lose part of a text to the size limit: the rest of a
    // long list is explained when the chat calls again.
    let mut explained = unclear.len().min(EXPLAINED);
    loop {
        let refusal = refusal(&unclear[..explained], unclear.len() - explained);
        if explained == 1 || crate::tool_output::fits(&refusal.text) {
            return Ok(Err(refusal));
        }
        explained -= 1;
    }
}

fn refusal(explained: &[Unclear], more: usize) -> Refusal {
    let mut text = "Nothing was changed.".to_owned();
    for one in explained {
        text.push(' ');
        text.push_str(&one.sentence);
    }
    if more > 0 {
        text.push_str(&format!(
            " {more} more numbers of this call are unclear too; the next call with them explains them."
        ));
    }
    let shown: Vec<i64> = explained
        .iter()
        .flat_map(|one| one.shown.iter().copied())
        .collect();
    if !shown.is_empty() {
        text.push_str(" Call again with the number you mean.");
    }
    Refusal { text, shown }
}

/// A memory the chat may name: one its tools may read or change, or one of
/// the person's own, which its head shows.
fn nameable(
    conn: &Connection,
    who: &Writer<'_>,
    reader: &Reader,
    id: i64,
) -> rusqlite::Result<Option<MemoryRow>> {
    Ok(get_agent_memory(conn, id, reader)?.filter(|memory| {
        who.owns(memory) || (memory.level == "global" && memory.owner_id == "self")
    }))
}

fn memory_verdict(
    conn: &Connection,
    old: &Numbers,
    who: &Writer<'_>,
    reader: &Reader,
    id: i64,
    texts: bool,
) -> rusqlite::Result<Verdict> {
    let meanings = memory_meanings(conn, old, id)?;
    if meanings.is_empty() {
        return Ok(Verdict::Is(id));
    }
    // Two shared memories with different ids are two memories. A row that was
    // never shared can still be the one the old number named: a store that
    // was restored from a backup forms new ids for it.
    let another = conn
        .prepare_cached("SELECT 1 FROM memories WHERE id = ?1 AND global_id IS NOT NULL")?
        .exists([id])?;
    judge(
        MEMORY,
        id,
        &meanings,
        |id| {
            Ok(nameable(conn, who, reader, id)?
                .map(|memory| Subject::of(id, texts.then_some(&memory.content))))
        },
        another,
    )
}

/// The memories a call that changes them names, or why it can't go on.
pub(crate) fn memories(
    conn: &Connection,
    old: &Numbers,
    who: &Writer<'_>,
    reader: &Reader,
    ids: &[i64],
) -> Outcome {
    resolve(ids, |id| memory_verdict(conn, old, who, reader, id, true))
}

/// What a number that is only read means: the rows to show, and a sentence
/// when one of them isn't simply the row with that number.
pub(crate) fn memory_read(
    conn: &Connection,
    old: &Numbers,
    who: &Writer<'_>,
    reader: &Reader,
    id: i64,
) -> rusqlite::Result<(Vec<i64>, Option<String>)> {
    Ok(read(
        MEMORY,
        id,
        memory_verdict(conn, old, who, reader, id, false)?,
    ))
}

fn read(noun: Noun, id: i64, verdict: Verdict) -> (Vec<i64>, Option<String>) {
    match verdict {
        Verdict::Is(row) if row == id => (vec![id], None),
        Verdict::Is(row) => (vec![row], Some(renamed(&[(id, row)], noun))),
        Verdict::Unclear(unclear) => (unclear.shown, Some(unclear.sentence)),
    }
}

fn note_verdict(
    conn: &Connection,
    old: &Numbers,
    scope: &NoteScope,
    id: i64,
    texts: bool,
) -> rusqlite::Result<Verdict> {
    let meanings: BTreeSet<Meaning> = old
        .notes
        .iter()
        .filter(|(number, _)| *number == id)
        .map(|(_, note)| note.map_or(Meaning::Unnamed, Meaning::Here))
        .collect();
    if meanings.is_empty() {
        return Ok(Verdict::Is(id));
    }
    judge(
        NOTE,
        id,
        &meanings,
        |id| {
            Ok(crate::context_db::note_in_scope_on(conn, id, scope)?
                .map(|note| Subject::of(id, texts.then_some(&note.content))))
        },
        false,
    )
}

/// [`memories`] for notes.
pub(crate) fn notes(conn: &Connection, old: &Numbers, scope: &NoteScope, ids: &[i64]) -> Outcome {
    resolve(ids, |id| note_verdict(conn, old, scope, id, true))
}

/// [`memory_read`] for notes.
pub(crate) fn note_read(
    conn: &Connection,
    old: &Numbers,
    scope: &NoteScope,
    id: i64,
) -> rusqlite::Result<(Vec<i64>, Option<String>)> {
    Ok(read(NOTE, id, note_verdict(conn, old, scope, id, false)?))
}

/// Says which row each old number of a call was, for its answer. Empty when
/// every number was the row's own.
pub(crate) fn renamed(renamed: &[(i64, i64)], noun: Noun) -> String {
    renamed
        .iter()
        .map(|(old, new)| {
            format!(
                "Before this chat moved to this computer, {old} was the number of {} {new}.",
                noun.one
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
#[path = "moved_numbers_tests.rs"]
mod tests;
/// Characters of a memory's text a row shows.
const PREVIEW_CHARS: usize = 200;

/// A memory's text as one row shows it: on one line, cut to its first
/// [`PREVIEW_CHARS`] characters.
pub(crate) fn preview(content: &str) -> String {
    let one_line: String = content
        .replace("\r\n", " ")
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if one_line.chars().count() <= PREVIEW_CHARS {
        return one_line;
    }
    let mut cut: String = one_line.chars().take(PREVIEW_CHARS).collect();
    cut.push('…');
    cut
}
