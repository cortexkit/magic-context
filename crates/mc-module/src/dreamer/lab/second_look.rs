use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use super::facts::{Fact, MAX_CARRIED};
use super::verdicts::Verdict;
use super::{embed, frozen, semantic, spec, Start};
use crate::search::lab::{ranked_memory_ids, MEMORY_SEARCH_DEFAULT_LIMIT};

const PER_FACT: usize = 5;
const SEARCH_TIMEOUT: &str = "second look memory search timed out";

impl Verdict {
    fn eligible(self) -> bool {
        matches!(
            self,
            Self::Keep | Self::Unsure | Self::Shorten | Self::Rewrite
        )
    }

    fn name(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Unsure => "unsure",
            Self::Shorten => "shorten",
            Self::Rewrite => "rewrite",
            Self::Merge => "merge",
            Self::Retire => "retire",
            Self::End => "end",
        }
    }
}

#[derive(Deserialize)]
struct Earlier {
    id: i64,
    verdict: Verdict,
}

pub(super) fn load(
    paths: &[PathBuf],
    root: &Path,
    live: &Path,
) -> Result<BTreeMap<i64, Verdict>, String> {
    let mut verdicts = BTreeMap::new();
    for path in paths {
        let file: Vec<Earlier> = spec::read_prior(path, root, live, "second_look.verdicts_from")?;
        verdicts.extend(file.into_iter().map(|entry| (entry.id, entry.verdict)));
    }
    Ok(verdicts)
}

pub(super) struct Selection {
    pub ids: Vec<i64>,
    pub report: Arc<Report>,
}

#[derive(Serialize)]
pub(super) struct Report {
    candidates: usize,
    touched: usize,
    over_cap: usize,
    by_fact: Vec<Touch>,
}

#[derive(Serialize)]
struct Touch {
    subject: String,
    ids: Vec<i64>,
}

pub(super) struct Reasons<'a> {
    pub report: &'a Report,
    pub earlier: &'a BTreeMap<i64, Verdict>,
    pub facts: &'a [Fact],
}

impl Reasons<'_> {
    pub(super) fn render_memory(&self, text: &mut String, id: i64) {
        writeln!(text, "Earlier verdict: {}", self.earlier[&id].name())
            .expect("a string is writable");
        for (fact, touch) in self.facts.iter().zip(&self.report.by_fact) {
            if touch.ids.contains(&id) {
                writeln!(text, "Sent back by: {fact}").expect("a string is writable");
            }
        }
    }
}

pub(super) async fn select(
    start: &Start,
    embedding: Option<&crate::embedding::Provider>,
) -> Result<Option<Selection>, String> {
    let Some(earlier) = &start.earlier else {
        return Ok(None);
    };
    let candidates = start.spec.memory_ids.len();
    let mut eligible = start
        .spec
        .memory_ids
        .iter()
        .copied()
        .filter(|id| earlier.get(id).is_some_and(|decision| decision.eligible()))
        .collect::<BTreeSet<_>>();
    let mut by_fact = start
        .prior_facts
        .iter()
        .map(|fact| Touch {
            subject: fact.subject.clone(),
            ids: Vec::new(),
        })
        .collect::<Vec<_>>();
    let mut touched = BTreeSet::new();
    let mut over_cap = BTreeSet::new();
    if !eligible.is_empty() && !by_fact.is_empty() {
        let (store, project) = (start.spec.store.clone(), start.spec.project.clone());
        let (mut conn, eligible, limit) = tokio::task::spawn_blocking(move || {
            let conn = frozen::open(&store)?;
            let limit = search_limit(&conn, &project, &mut eligible)?;
            Ok::<_, String>((conn, eligible, limit))
        })
        .await
        .map_err(|error| error.to_string())??;
        let eligible = Arc::new(eligible);
        if !eligible.is_empty() {
            for (fact, touch) in start.prior_facts.iter().zip(&mut by_fact) {
                let query = format!("{}: {}", fact.subject, fact.change);
                let deadline = Instant::now() + frozen::SEARCH_LIMIT;
                let embedded = tokio::time::timeout_at(deadline.into(), embed(embedding, &query))
                    .await
                    .map_err(|_| SEARCH_TIMEOUT.to_owned())?;
                let (project, eligible) = (start.spec.project.clone(), eligible.clone());
                let hits;
                (conn, hits) = tokio::task::spawn_blocking(move || {
                    let result = frozen::search_with_limit(
                        &mut conn,
                        deadline.saturating_duration_since(Instant::now()),
                        SEARCH_TIMEOUT,
                        |conn| {
                            Ok(ranked_memory_ids(
                                super::FrozenMemoryRead::from_frozen_memory_copy(conn),
                                &project,
                                &query,
                                limit,
                                semantic(&embedded),
                            )
                            .filter(|id| eligible.contains(id))
                            .take(PER_FACT)
                            .collect::<Vec<_>>())
                        },
                    );
                    (conn, result)
                })
                .await
                .map_err(|error| error.to_string())?;
                for id in hits? {
                    if touched.contains(&id) || touched.len() < MAX_CARRIED {
                        touched.insert(id);
                        touch.ids.push(id);
                    } else {
                        over_cap.insert(id);
                    }
                }
            }
        }
    }
    let report = Report {
        candidates,
        touched: touched.len(),
        over_cap: over_cap.len(),
        by_fact,
    };
    Ok(Some(Selection {
        ids: touched.into_iter().collect(),
        report: Arc::new(report),
    }))
}

fn search_limit(
    conn: &Connection,
    project: &str,
    eligible: &mut BTreeSet<i64>,
) -> Result<usize, String> {
    let mut lookup = || -> rusqlite::Result<usize> {
        let mut statement = conn.prepare(
            "SELECT id, superseded_by_memory_id IS NULL FROM memories
            WHERE level='project' AND owner_id=?1 AND status IN ('active','permanent')
              AND (expires_at IS NULL OR expires_at > ?2)",
        )?;
        let rows = statement
            .query_map(params![project, crate::memory_writes::now_ms()], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?))
            })?;
        let mut live = BTreeSet::new();
        let mut skipped = 0;
        for row in rows {
            let (id, current) = row?;
            if current && eligible.contains(&id) {
                live.insert(id);
            } else {
                skipped += 1;
            }
        }
        *eligible = live;
        // A ranked page can put every non-candidate ahead of its first candidate.
        Ok(MEMORY_SEARCH_DEFAULT_LIMIT.max(skipped + PER_FACT))
    };
    lookup().map_err(|error| format!("reading second look candidates: {error}"))
}
