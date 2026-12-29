//! The second turn reads the memories' vectors once for all of a
//! publication's facts, and shows each fact the memories it would have shown
//! had it read them again for every fact.

use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::trace::{TraceEvent, TraceEventCodes};

use super::test_support::store_with_candidates;
use super::*;

const WORDS: [&str; 8] = [
    "releases",
    "reviewers",
    "crates",
    "parser",
    "cache",
    "zebra",
    "lint",
    "tagging",
];
const TEAM: &str = "team";

/// Small numbers in a fixed order.
struct Seed(u64);

impl Seed {
    fn below(&mut self, limit: u64) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit) as usize
    }

    fn text(&mut self) -> String {
        let count = 3 + self.below(5);
        (0..count)
            .map(|_| WORDS[self.below(8)])
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Few distinct values, so that memories tie.
    fn vector(&mut self) -> Vec<f32> {
        (0..6).map(|_| self.below(3) as f32 - 0.5).collect()
    }
}

fn fill(db: &ContextDb, seed: &mut Seed) {
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for id in 1..=500_i64 {
            let (level, owner) = [
                ("project", "project"),
                ("project", "project"),
                ("workspace", TEAM),
                ("project", "another"),
            ][seed.below(4)];
            let status = ["active", "active", "permanent", "archived"][seed.below(4)];
            tx.execute(
                "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                    normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status)
                 VALUES (?1, ?2, ?3, 'swe:constraints', 'CONSTRAINTS', ?4, ?1, 0, 0, 0, 0, ?5)",
                params![id, level, owner, seed.text(), status],
            )
            .unwrap();
            for model in ["one", "two"] {
                if seed.below(6) == 0 {
                    continue;
                }
                let mut vector = seed.vector();
                if seed.below(20) == 0 {
                    // A vector of another length is compared with nothing.
                    vector.pop();
                }
                tx.execute(
                    "INSERT INTO memory_embeddings (memory_id, embedding, model_id) VALUES (?1, ?2, ?3)",
                    params![id, crate::embedding::encode(&vector), model],
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
        conn.execute_batch("ANALYZE").unwrap();
    });
}

#[test]
fn one_read_of_the_vectors_shows_each_fact_the_neighbours_it_had() {
    static VECTOR_READS: AtomicUsize = AtomicUsize::new(0);

    let (_dir, db, job) = store_with_candidates();
    let mut seed = Seed(0x9e37_79b9_7f4a_7c15);
    fill(&db, &mut seed);
    let facts: Vec<FactRow> = (1..=18)
        .map(|id| FactRow {
            id: 1_000 + id,
            project: "project".into(),
            publication: if id < 10 {
                job.continuation.publication_id.clone()
            } else {
                "earlier".into()
            },
            category: "CONSTRAINTS".into(),
            content: seed.text(),
            anchor_known: id % 2 == 0,
            attempts: 0,
            reason: None,
        })
        .collect();
    let reader = Reader::default();
    db.with_connection(|conn| {
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event: TraceEvent<'_>| {
                if let TraceEvent::Stmt(statement, _) = event {
                    if statement.sql().contains("FROM memory_embeddings") {
                        VECTOR_READS.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }),
        )
        .unwrap();
    });
    let mut shown = 0;
    for workspace in [None, Some(TEAM)] {
        let owners = if workspace.is_some() { 2 } else { 1 };
        for (name, models) in [
            ("one model", vec![Some("one"); 18]),
            // The provider changed its model, and it failed for some facts.
            (
                "two models",
                (0..18)
                    .map(|fact| match fact {
                        3 | 11 => None,
                        0..=8 => Some("one"),
                        _ => Some("two"),
                    })
                    .collect(),
            ),
            ("no embedding", vec![None; 18]),
        ] {
            let queries: Vec<Option<(Vec<f32>, String)>> = models
                .iter()
                .map(|model| model.map(|model| (seed.vector(), model.to_owned())))
                .collect();
            let used = models.iter().flatten().collect::<BTreeSet<_>>().len();
            VECTOR_READS.store(0, Ordering::SeqCst);
            let (prompt, lexical_only) =
                prompt_facts(&db, &job, workspace, &facts, &queries, None, &reader)
                    .unwrap()
                    .unwrap();
            assert_eq!(
                VECTOR_READS.load(Ordering::SeqCst),
                used * owners,
                "{name}: the vectors are read once for each model and owner"
            );
            let mut any_lexical = false;
            for (fact, query) in facts.iter().zip(&queries) {
                let (expected, lexical) = db
                    .with_connection(|conn| {
                        neighbours_reading_every_vector(
                            conn,
                            conn,
                            &job,
                            workspace,
                            &fact.content,
                            query
                                .as_ref()
                                .map(|(vector, model)| (vector.as_slice(), model.as_str())),
                            &reader,
                        )
                    })
                    .unwrap();
                any_lexical |= lexical;
                let found = &prompt[&fact.id];
                assert_eq!(found.neighbours, expected, "{name}: fact {}", fact.id);
                assert_eq!(found.content, fact.content);
                assert_eq!(found.backlog, fact.publication == "earlier");
                shown += expected.len();
            }
            assert_eq!(lexical_only, any_lexical, "{name}");
        }
    }
    assert!(shown > 100, "{shown}");
}

/// [`neighbours`] as it was, reading and decoding the vectors for each fact.
fn neighbours_reading_every_vector(
    conn: &Connection,
    lexical_source: &Connection,
    job: &Job,
    workspace: Option<&str>,
    fact: &str,
    query: Option<(&[f32], &str)>,
    reader: &Reader,
) -> rusqlite::Result<(Vec<Neighbour>, bool)> {
    let project = &job.project;
    let agent = job.own_agent();
    let mut lexical = if let Some(agent) = agent {
        owner_words(
            lexical_source,
            "agent",
            agent,
            fact,
            NEIGHBOUR_SHORTLIST_CAP,
            reader,
        )
    } else {
        crate::search::sources::memory_words(
            lexical_source,
            project,
            fact,
            NEIGHBOUR_SHORTLIST_CAP,
            reader,
        )
    };
    if let Some(workspace) = workspace {
        lexical.extend(owner_words(
            lexical_source,
            "workspace",
            workspace,
            fact,
            NEIGHBOUR_SHORTLIST_CAP,
            reader,
        ));
    }
    let mut semantic: Vec<i64> = Vec::new();
    let mut scores = BTreeMap::new();
    if let Some((vector, model)) = query {
        let mut stored: Vec<(i64, Vec<f32>)> = if let Some(agent) = agent {
            owner_vectors(conn, "agent", agent, model, reader)
        } else {
            crate::search::sources::memory_vectors(conn, project, model, reader)
                .into_iter()
                .collect()
        };
        if let Some(workspace) = workspace {
            stored.extend(owner_vectors(conn, "workspace", workspace, model, reader));
        }
        let mut scored: Vec<(i64, f64)> = stored
            .iter()
            .filter(|(_, stored)| stored.len() == vector.len())
            .map(|(id, stored)| (*id, crate::embedding::similarity(vector, stored)))
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        for (id, score) in scored {
            scores.insert(id, score);
            semantic.push(id);
        }
    }
    let cap = NEIGHBOUR_SHORTLIST_CAP * if workspace.is_some() { 3 } else { 2 };
    let mut ordered: Vec<i64> = Vec::new();
    for id in lexical {
        if ordered.len() < cap && !ordered.contains(&id) {
            ordered.push(id);
        }
    }
    for id in &semantic {
        if ordered.len() >= cap {
            break;
        }
        if !ordered.contains(id)
            && neighbour_of(conn, project, workspace, agent, *id, reader)?.is_some()
        {
            ordered.push(*id);
        }
    }
    let mut candidates = Vec::new();
    for id in ordered {
        candidates.extend(neighbour_of(conn, project, workspace, agent, id, reader)?);
    }
    Ok((
        rank_neighbours(fact, candidates, &scores),
        semantic.is_empty(),
    ))
}
