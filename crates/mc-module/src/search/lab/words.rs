//! The words of a project's summaries, kept between the searches of one
//! review.
//!
//! Scoring a summary means cleaning its texts and splitting them into words,
//! which for thousands of summaries takes seconds. The result fits in a few
//! numbers per summary and changes only when a summary does, so a search
//! compares numbers and reads the texts of only the summaries it shows.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{params, Connection, OptionalExtension};

use super::{show, text, Stop};

/// Which of a summary's texts a score is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Field {
    Title,
    Content,
    Detail,
}

const FIELDS: [Field; 3] = [Field::Title, Field::Content, Field::Detail];

impl Field {
    pub(super) fn column(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Content => "content",
            Self::Detail => "p1",
        }
    }
}

pub(super) struct Summary {
    pub(super) id: i64,
    pub(super) start: i64,
    pub(super) end: i64,
    /// The numbers of its words in order, each with a bit for every text of
    /// the summary that has the word.
    words: Box<[u32]>,
}

/// A word's number leaves this many low bits for [`FIELDS`].
const FIELD_BITS: u32 = FIELDS.len() as u32;

impl Summary {
    /// The best match of the query's words among the summary's texts. On a
    /// tie the later text wins.
    pub(super) fn best(&self, wanted: &[Option<u32>]) -> Option<(f64, Field)> {
        let mut matched = [0; FIELDS.len()];
        for word in wanted.iter().flatten() {
            let at = self
                .words
                .partition_point(|packed| packed >> FIELD_BITS < *word);
            let Some(packed) = self
                .words
                .get(at)
                .filter(|packed| *packed >> FIELD_BITS == *word)
            else {
                continue;
            };
            for (bit, matched) in matched.iter_mut().enumerate() {
                *matched += (packed >> bit & 1) as usize;
            }
        }
        let (matched, field) = matched
            .into_iter()
            .zip(FIELDS)
            .max_by_key(|(matched, _)| *matched)
            .expect("a summary has texts");
        (matched > 0).then(|| (text::keyword_share(matched, wanted.len()), field))
    }
}

/// What the store says about one chat's summaries without reading them. The
/// store counts every summary added, changed or removed in a chat, whatever
/// program does it, so the same state means the same summaries.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ChatState {
    /// The harnesses under which the chat belongs to the project.
    harnesses: Vec<String>,
    /// `None` when nothing has changed in the chat since the store began to
    /// count.
    counted: Option<(String, i64)>,
    /// How many summaries the chat has and the newest one's id. Ids are never
    /// used again. Read only where `counted` cannot tell two states apart.
    present: Option<(i64, i64)>,
}

struct Chat {
    state: ChatState,
    summaries: Vec<Summary>,
}

#[derive(Default)]
pub(super) struct SummaryWords {
    numbers: HashMap<Box<str>, u32>,
    chats: BTreeMap<String, Chat>,
    /// Summaries read from the store, so a test can see what a search reads.
    pub(super) read: usize,
}

const NONE: &[Summary] = &[];

impl SummaryWords {
    pub(super) fn of(&self, chat: &str) -> &[Summary] {
        self.chats
            .get(chat)
            .map_or(NONE, |chat| chat.summaries.as_slice())
    }

    /// The numbers of a query's words; `None` for a word no summary has.
    pub(super) fn wanted(&self, query: &str) -> Vec<Option<u32>> {
        text::query_terms(query)
            .iter()
            .map(|word| self.numbers.get(word.as_str()).copied())
            .collect()
    }

    /// Bring the copy level with what `conn` reads now: the summaries of
    /// `chats` that belong to `project`. An error can leave a chat out, which
    /// the next call reads again.
    pub(super) fn sync<'a>(
        &mut self,
        conn: &Connection,
        project: &str,
        chats: impl Iterator<Item = &'a str>,
        stop: Stop<'_>,
    ) -> Result<(), String> {
        let mut states = states(conn, project)?;
        for name in chats {
            let Some(mut state) = states.remove(name) else {
                self.chats.remove(name);
                continue;
            };
            if state.counted.is_none() {
                state.present = Some(present(conn, name)?);
            }
            let known = self.chats.get(name);
            if known.is_some_and(|known| known.state == state) {
                continue;
            }
            let added = match known {
                Some(known) => added(conn, name, known, &state)?,
                None => None,
            };
            let mut summaries = match added {
                Some(_) => self.chats.remove(name).expect("a known chat").summaries,
                None => {
                    self.chats.remove(name);
                    Vec::new()
                }
            };
            self.read(conn, project, name, added, stop, &mut summaries)?;
            summaries.shrink_to_fit();
            self.chats
                .insert(name.to_owned(), Chat { state, summaries });
        }
        Ok(())
    }

    fn read(
        &mut self,
        conn: &Connection,
        project: &str,
        chat: &str,
        after: Option<i64>,
        stop: Stop<'_>,
        summaries: &mut Vec<Summary>,
    ) -> Result<(), String> {
        let mut statement = conn
            .prepare_cached(
                "SELECT c.id, c.start_message, c.end_message, c.title, c.content, c.p1
                   FROM compartments c
                   JOIN session_projects p ON p.session_id = c.session_id AND p.harness = c.harness
                  WHERE c.session_id = ?1 AND p.project_path = ?2 AND c.id > ?3",
            )
            .map_err(show)?;
        let mut rows = statement
            .query(params![chat, project, after.unwrap_or(i64::MIN)])
            .map_err(show)?;
        while let Some(row) = rows.next().map_err(show)? {
            stop.check()?;
            self.read += 1;
            let mut words = HashMap::<u32, u32>::new();
            for (bit, column) in (3..3 + FIELDS.len()).enumerate() {
                let text: Option<String> = row.get(column).map_err(show)?;
                for word in text::content_terms(text.as_deref().unwrap_or("")) {
                    *words.entry(self.number(word)).or_default() |= 1 << bit;
                }
            }
            let mut words: Vec<_> = words
                .into_iter()
                .map(|(number, fields)| number << FIELD_BITS | fields)
                .collect();
            words.sort_unstable();
            summaries.push(Summary {
                id: row.get(0).map_err(show)?,
                start: row.get(1).map_err(show)?,
                end: row.get(2).map_err(show)?,
                words: words.into(),
            });
        }
        Ok(())
    }

    fn number(&mut self, word: String) -> u32 {
        let next = self.numbers.len() as u32;
        *self.numbers.entry(word.into_boxed_str()).or_insert(next)
    }

    /// The bytes the copy holds, without what the allocator adds.
    pub(super) fn bytes(&self) -> usize {
        let words = self.numbers.keys().map(|word| word.len()).sum::<usize>()
            + self.numbers.capacity() * (size_of::<(Box<str>, u32)>() + 1);
        let chats = self
            .chats
            .values()
            .map(|chat| {
                size_of_val(chat.summaries.as_slice())
                    + chat
                        .summaries
                        .iter()
                        .map(|summary| size_of_val(&*summary.words))
                        .sum::<usize>()
            })
            .sum::<usize>();
        words + chats
    }
}

fn states(conn: &Connection, project: &str) -> Result<HashMap<String, ChatState>, String> {
    let mut statement = conn
        .prepare_cached(
            "SELECT p.session_id, p.harness, v.generation, v.version
               FROM session_projects p
               LEFT JOIN compartment_history_versions v ON v.session_id = p.session_id
              WHERE p.project_path = ?1 ORDER BY p.session_id, p.harness",
        )
        .map_err(show)?;
    let mut rows = statement.query([project]).map_err(show)?;
    let mut states = HashMap::<String, ChatState>::new();
    while let Some(row) = rows.next().map_err(show)? {
        let generation: Option<String> = row.get(2).map_err(show)?;
        let version: Option<i64> = row.get(3).map_err(show)?;
        states
            .entry(row.get(0).map_err(show)?)
            .or_insert_with(|| ChatState {
                harnesses: Vec::new(),
                counted: generation.zip(version),
                present: None,
            })
            .harnesses
            .push(row.get(1).map_err(show)?);
    }
    Ok(states)
}

fn present(conn: &Connection, chat: &str) -> Result<(i64, i64), String> {
    conn.prepare_cached(
        "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM compartments WHERE session_id = ?1",
    )
    .map_err(show)?
    .query_row([chat], |row| Ok((row.get(0)?, row.get(1)?)))
    .map_err(show)
}

/// The id after which every summary is new, when new summaries are the only
/// change since `known` was read. A chat that is being written gets a summary
/// every few minutes, and the thousands before it need no second reading.
fn added(
    conn: &Connection,
    chat: &str,
    known: &Chat,
    state: &ChatState,
) -> Result<Option<i64>, String> {
    let (Some((before, from)), Some((now, to))) = (&known.state.counted, &state.counted) else {
        return Ok(None);
    };
    if before != now || known.state.harnesses != state.harnesses {
        return Ok(None);
    }
    let newest = known.summaries.iter().map(|summary| summary.id).max();
    let newest = newest.unwrap_or(0);
    let new: Option<i64> = conn
        .prepare_cached("SELECT COUNT(*) FROM compartments WHERE session_id = ?1 AND id > ?2")
        .map_err(show)?
        .query_row(params![chat, newest], |row| row.get(0))
        .optional()
        .map_err(show)?;
    // Each change counts once. If as many summaries are new as there were
    // changes, nothing older was touched; the total also shows one that was
    // replaced without being counted as removed.
    let (total, _) = present(conn, chat)?;
    Ok(
        (new == Some(to - from) && total == known.summaries.len() as i64 + to - from)
            .then_some(newest),
    )
}
