//! Recheck the rows and evidence observed by a keeper session before writing.

use chrono::NaiveDate;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use super::lines::{Line, Lines};
use super::mirror::WatchedFile;
use crate::dreamer::tasks::{directive::PROJECT_RULES, verify::manifest::js_trim};
use crate::memory_profile::{visibility::Reader, Profile};
use crate::memory_writes::{get_memory, normalized_hash, MemoryRow};

pub(crate) fn declaration(profile: &Profile) -> Option<&Value> {
    profile.body["tasks"].as_array()?.iter().find(|task| {
        task["kind"].as_str() == Some(super::session::KIND)
            && task["enabled"].as_bool().unwrap_or(true)
    })
}

/// The categories that the project's memory pack gives its keeper task; none
/// when the pack has no such task. Read them once and pass them on: a pass, a
/// restart recovery and an answer to a proposal each check many memories. The
/// read gate separately checks which of those categories the project may see.
pub(crate) fn categories(profile: &Profile) -> Vec<String> {
    declaration(profile)
        .and_then(|task| task["categories"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|category| category.as_str().map(str::to_owned))
        .collect()
}

/// The coding pack's, for tests of projects that have that pack.
#[cfg(test)]
pub(crate) fn coding_categories() -> &'static [String] {
    static CATEGORIES: std::sync::LazyLock<Vec<String>> =
        std::sync::LazyLock::new(|| categories(&crate::memory_profile::bundled_swe().unwrap()));
    &CATEGORIES
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Keep,
    Unsure,
    Rewrite,
    Shorten,
    Retire,
    Merge,
    End,
}

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Unsure => "unsure",
            Self::Rewrite => "rewrite",
            Self::Shorten => "shorten",
            Self::Retire => "retire",
            Self::Merge => "merge",
            Self::End => "end",
        }
    }

    pub(super) fn changes_row(self) -> bool {
        !matches!(self, Self::Keep | Self::Unsure)
    }

    fn changes_text(self) -> bool {
        matches!(self, Self::Rewrite | Self::Shorten)
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Verdict {
    pub(crate) id: i64,
    #[serde(rename = "verdict")]
    pub(crate) kind: Kind,
    pub(crate) confidence: u8,
    pub(crate) note: String,
    pub(crate) into: Option<i64>,
    pub(crate) new_text: Option<String>,
    pub(crate) until: Option<String>,
    #[serde(default, deserialize_with = "date")]
    pub(crate) until_date: Option<NaiveDate>,
}

impl Verdict {
    /// A merge that leaves the surviving memory its own text.
    pub(super) fn is_plain_merge(&self) -> bool {
        self.kind == Kind::Merge && self.new_text.is_none()
    }
}

fn date<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<NaiveDate>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|date| date.parse().map_err(serde::de::Error::custom))
        .transpose()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Protected,
    ProtectedSurvivor,
    Stale,
    IneligibleSurvivor,
    ChangedFile,
    MergeConflict,
    Unrecordable,
    OpenProposal,
    Text,
    Duplicate,
    EndDate,
}

impl Refusal {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Protected => "protected",
            Self::ProtectedSurvivor => "protected survivor",
            Self::Stale => "no longer active at the observed revision",
            Self::IneligibleSurvivor => "survivor is outside the keeper's project categories",
            Self::ChangedFile => "watched file changed or is missing",
            Self::MergeConflict => "merge conflicts with a retire or another merge",
            Self::Unrecordable => "unrecordable",
            Self::OpenProposal => "memory already has an open proposal",
            Self::Text => "text must contain 1 to 20,000 characters",
            Self::Duplicate => "the same text is live in this category",
            Self::EndDate => "until_date has already passed or has no local expiry",
        }
    }

    pub(super) fn next_look_days(self) -> u64 {
        match self {
            Self::ProtectedSurvivor | Self::IneligibleSurvivor | Self::Unrecordable => 14,
            _ => 0,
        }
    }
}

pub(crate) struct Row {
    pub(crate) memory: MemoryRow,
    pub(crate) protected: bool,
    pub(crate) source_branch: Option<String>,
    pub(crate) expires_at: Option<i64>,
    pub(crate) open_proposal: bool,
}

/// A keeper can only inspect a row of its own project. Return `None` for a
/// deleted row, which finalization handles separately from hidden rows.
pub(super) fn readable(
    conn: &Connection,
    project: &str,
    id: i64,
    reader: &Reader,
) -> rusqlite::Result<Option<bool>> {
    conn.query_row(
        "SELECT level='project' AND owner_id=?1 AND mc_memory_visible(category,sensitive,?3)
           FROM memories WHERE id=?2",
        params![project, id, reader.sql_arg()],
        |r| r.get(0),
    )
    .optional()
}

pub(super) fn row(
    conn: &Connection,
    project: &str,
    id: i64,
    reader: &Reader,
) -> rusqlite::Result<Option<Row>> {
    if readable(conn, project, id, reader)? != Some(true) {
        return Ok(None);
    }
    stored_row(conn, id)
}

/// The row whatever project it belongs to and whoever may read it, for checks
/// that show nothing of it.
pub(super) fn stored_row(conn: &Connection, id: i64) -> rusqlite::Result<Option<Row>> {
    let Some(memory) = get_memory(conn, id)? else {
        return Ok(None);
    };
    conn.query_row(
        &format!(
            "SELECT {}, source_branch, expires_at, EXISTS(
                 SELECT 1 FROM keeper_proposals WHERE memory_id=m.id AND status='open'
             ) FROM memories m WHERE id=?1",
            crate::keeper_protect::PROTECTED,
        ),
        [id],
        |r| {
            Ok(Row {
                memory: memory.clone(),
                protected: r.get(0)?,
                source_branch: r.get(1)?,
                expires_at: r.get(2)?,
                open_proposal: r.get(3)?,
            })
        },
    )
    .map(Some)
}

impl Row {
    pub(crate) fn active(&self, project: &str, now: i64) -> bool {
        self.memory.is_project_owned_by(project)
            && self.memory.status == "active"
            && self.memory.superseded_by_memory_id.is_none()
            && self.expires_at.is_none_or(|expires| expires > now)
    }

    /// Whether the memory is in one of the keeper's [`categories`].
    pub(crate) fn in_categories(&self, categories: &[String]) -> bool {
        categories.contains(&self.memory.category_id)
    }
}

pub(crate) fn watched_unchanged(watched: &[WatchedFile], lines: Option<&Lines>) -> bool {
    let shown = lines.map_or(&[][..], |lines| lines.shown.as_slice());
    watched.iter().all(|file| file.unchanged(shown))
}

fn covered(row: &Row, shown: &[Line], current: Option<&Lines>) -> bool {
    let Some(current) = current else {
        return false;
    };
    let saw = |name: &str| shown.iter().any(|line| line.name == name);
    if let Some(branch) = &row.source_branch {
        if current.live.iter().any(|line| &line.name == branch) {
            return saw(branch);
        }
    }
    !current.live.is_empty() && current.live.iter().all(|line| saw(&line.name))
}

/// A checked value for the text replacement path, including proposal accepts.
pub(crate) fn text<'a>(
    conn: &Connection,
    row: &MemoryRow,
    text: &'a str,
) -> rusqlite::Result<Result<(&'a str, String), TextError>> {
    let text = js_trim(text);
    if text.is_empty() || text.encode_utf16().count() > 20_000 {
        return Ok(Err(TextError::Length));
    }
    let hash = normalized_hash(text);
    let duplicate = conn
        .query_row(
            &format!(
                "SELECT id FROM memories WHERE level=?1 AND owner_id=?2 AND category=?3
                   AND normalized_hash=?4 AND id<>?5 AND {} ORDER BY id LIMIT 1",
                crate::context_migrations::LIVE,
            ),
            params![row.level, row.owner_id, row.category_id, hash, row.id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match duplicate {
        Some(id) => Err(TextError::Duplicate(id)),
        None => Ok((text, hash)),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextError {
    Length,
    Duplicate(i64),
}

/// Why a row-changing verdict becomes a proposal instead of applying
/// itself. The keeper applies a verdict itself only when its confidence
/// reaches `apply_min_confidence` (`dreamer.tasks.keeper.apply_min_confidence`,
/// 101 proposes everything); the other rules below are unchanged.
/// The threshold rides with the verdict's other recheck inputs.
#[allow(clippy::too_many_arguments)]
pub(super) fn proposal_reason(
    conn: &Connection,
    verdict: &Verdict,
    source: &Row,
    survivor: Option<&Row>,
    shown: &[Line],
    current: Option<&Lines>,
    today: NaiveDate,
    apply_min_confidence: u64,
) -> rusqlite::Result<Option<String>> {
    if !verdict.kind.changes_row() {
        return Ok(None);
    }
    let reason = if apply_min_confidence > 100 {
        "applying by itself is off".to_owned()
    } else if (verdict.confidence as u64) < apply_min_confidence {
        format!("confidence below {apply_min_confidence}")
    } else if verdict.kind == Kind::Merge && verdict.new_text.is_some() {
        "merge changes survivor text".to_owned()
    } else if verdict.kind.changes_text() && source.memory.category_id == PROJECT_RULES {
        // Agents follow a rule's exact words, so a person decides on new ones.
        // The category says that it's a rule in every language; its wording
        // would say so only in the languages somebody wrote patterns for.
        "new text for a project rule".to_owned()
    } else if verdict.kind == Kind::Rewrite
        && verdict.new_text.as_deref().is_some_and(|new| {
            js_trim(new).encode_utf16().count() * 2
                < js_trim(&source.memory.content).encode_utf16().count()
        })
    {
        "rewrite drops more than half the text".to_owned()
    } else if !covered(source, shown, current) {
        "session did not show the memory's live lines".to_owned()
    } else if survivor.is_some_and(|row| row.open_proposal) {
        "survivor already has an open proposal".to_owned()
    } else if matches!(verdict.kind, Kind::Merge | Kind::Retire)
        && survived_today(conn, verdict.id, today)?
    {
        "memory already survived a merge today".to_owned()
    } else if was_undone(conn, &source.memory, verdict.kind)? {
        "previous keeper change was undone or supplied the current text".to_owned()
    } else {
        return Ok(None);
    };
    Ok(Some(reason))
}

fn survived_today(conn: &Connection, id: i64, today: NaiveDate) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_history h JOIN memory_journal j USING(decision_key)
           WHERE h.memory_id=?1 AND j.operation IN ('keeper_merge', 'keeper_accept_merge')
             AND json_valid(j.after_json) AND json_extract(j.after_json,'$.survivorId')=?1
             AND json_extract(j.after_json,'$.evidence.local_date')=?2)",
        params![id, today.to_string()],
        |r| r.get(0),
    )
}

fn was_undone(conn: &Connection, row: &MemoryRow, kind: Kind) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare_cached(
        "SELECT j.decision_key, j.operation, j.after_json, h.previous_text, h.after_text
           FROM memory_history h JOIN memory_journal j USING(decision_key)
          WHERE h.memory_id=?1 AND (j.operation GLOB 'keeper_*'
             OR j.operation IN ('ctx_memory_restore','ctx_memory_update','person_undo','person_undo_run'))
          ORDER BY h.revision, j.id",
    )?;
    let mut history = statement.query([row.id])?;
    let mut prior = Vec::<(String, String)>::new();
    let operation = format!("keeper_{}", kind.name());
    while let Some(entry) = history.next()? {
        let key: String = entry.get(0)?;
        let change: String = entry.get(1)?;
        let before: String = entry.get(3)?;
        let after: String = entry.get(4)?;
        if key.starts_with("dream-run:") && change.starts_with("keeper_") {
            if kind.changes_text() && before != after && after == row.content {
                return Ok(true);
            }
            // A merge writes history on both rows. Only the source got a
            // merge verdict, and only its undo makes a repeated merge a proposal.
            if change == operation && key.rsplit(':').next() == Some(&row.id.to_string()) {
                prior.push((key, before));
            }
        } else if !prior.is_empty() {
            match change.as_str() {
                "ctx_memory_restore" => return Ok(true),
                "ctx_memory_update" if prior.iter().any(|(_, text)| text == &after) => {
                    return Ok(true);
                }
                "person_undo" | "person_undo_run" => {
                    let evidence = entry
                        .get::<_, Option<String>>(2)?
                        .and_then(|value| serde_json::from_str::<Value>(&value).ok())
                        .unwrap_or_default();
                    let evidence = &evidence["evidence"];
                    if prior.iter().any(|(key, _)| {
                        evidence["restoredDecisionKey"].as_str() == Some(key)
                            || evidence["runId"].as_i64().is_some_and(|run| {
                                key.starts_with(&format!("dream-run:{run}:keeper:"))
                            })
                    }) {
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(false)
}
