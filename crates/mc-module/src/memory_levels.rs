//! Who a new memory belongs to and who wrote it: its level and owner, the
//! profile category id of the tag it was written under, and the profile that
//! wrote it. They are columns of the memory row itself (migration 106 folded
//! the old `memory_placement` sidecar into it); this module decides them.

use std::collections::BTreeMap;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::memory_categories::Categories;
use crate::memory_profile::MemoryContext;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginProfile {
    pub name: String,
    pub version: String,
    pub digest: String,
}

/// What a session's writes record about who wrote a memory, taken from its
/// memory context once. `None` when the context has no frozen tag-to-id
/// lookup (`category_ids`): an old or degraded context, whose writes stay
/// unplaced rather than guessed. A refused profile choice always gives an
/// authority, so its writes are refused whatever shape its stored context
/// has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority {
    pub project_id: Option<String>,
    /// Entorhinal's id for the workspace the session's project belongs to:
    /// the owner of the session's workspace memories. `None` when the project
    /// is in no workspace.
    pub workspace_id: Option<String>,
    pub profile: Option<OriginProfile>,
    pub state: String,
    pub snapshot_digest: Option<String>,
    pub category_ids: BTreeMap<String, String>,
    /// The levels each category id of the session's profile may be filed at
    /// (its `allowed_levels`). The profile is the one the session's prompts
    /// render from: the chosen one, or the bundled coding profile when the
    /// context chose none.
    pub category_levels: BTreeMap<String, Vec<String>>,
    /// The categories of that same profile, and whether the session may
    /// write memories at all.
    pub categories: Categories,
}

impl Authority {
    pub(crate) fn from_context(context: &MemoryContext) -> Option<Self> {
        let categories = Categories::of_context(context);
        let category_ids = match context.category_ids.clone() {
            Some(ids) => ids,
            // Without an authority a write takes the bundled coding
            // profile's categories, which a refused choice must never give.
            // An empty lookup files nothing; the refusal stops the write
            // before it is needed.
            None if categories.refused().is_some() => BTreeMap::new(),
            None => return None,
        };
        let pin = &context.profile;
        let state = pin.state.clone();
        // Only a chosen profile names the writer; a refused choice does not.
        let profile = matches!(state.as_str(), "resolved" | "entorhinal_not_answering")
            .then(|| {
                Some(OriginProfile {
                    name: pin.name.clone()?,
                    version: pin.version.clone()?,
                    digest: pin.digest.clone()?,
                })
            })
            .flatten();
        Some(Self {
            project_id: context.project_id.clone(),
            workspace_id: context.workspace_id.clone(),
            profile,
            state,
            snapshot_digest: context.snapshot_digest.clone(),
            category_ids,
            // A profile that can't be loaded declares no category, so no
            // write beyond the project level is allowed.
            category_levels: categories
                .all()
                .map(|category| (category.id.clone(), category.levels.clone()))
                .collect(),
            categories,
        })
    }

    /// Whether the session's profile lets a memory under `category_id` be
    /// filed at `level`. A category the profile doesn't declare allows none.
    pub fn allows(&self, category_id: &str, level: &str) -> bool {
        self.category_levels
            .get(category_id)
            .is_some_and(|levels| levels.iter().any(|allowed| allowed == level))
    }
}

/// The memory categories a writer with `authority` files under: its
/// session's profile's, or the bundled coding profile's for a session
/// without a memory context.
pub fn categories(authority: Option<&Authority>) -> &Categories {
    match authority {
        Some(authority) => &authority.categories,
        None => Categories::bundled(),
    }
}

/// Who writes new memories, and from which messages.
#[derive(Debug, Clone, Copy)]
pub struct Placer<'a> {
    pub authority: Option<&'a Authority>,
    pub ordinals: &'a [(u64, u64)],
}

fn refuse(code: &str) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(code.to_owned())))
}

/// The refusal code a write here fails with, when its error carries one.
pub fn refusal_code(error: &rusqlite::Error) -> Option<String> {
    match error {
        rusqlite::Error::ToSqlConversionFailure(inner) => Some(inner.to_string()),
        _ => None,
    }
}

/// The profile category id of a tag: what the writer's profile maps it to,
/// or, for a tag the profile does not declare (an older name) or a writer
/// with no memory context, the coding profile's map as the schema migration
/// froze it. A tag no map knows is `mc:unmapped`.
pub fn category_id(tag: &str, authority: Option<&Authority>) -> String {
    authority
        .and_then(|authority| authority.category_ids.get(tag))
        .cloned()
        .unwrap_or_else(|| crate::context_migrations::frozen_category_id(tag).to_owned())
}

/// A memory's level and owner.
pub fn owner_of(conn: &Connection, id: i64) -> rusqlite::Result<Owner> {
    conn.query_row(
        "SELECT level, owner_id FROM memories WHERE id = ?1",
        [id],
        |row| {
            Ok(Owner {
                kind: row.get(0)?,
                id: row.get(1)?,
            })
        },
    )
}

/// The owner every source of a merge shares, resolved before any of them
/// changes. Sources that disagree refuse as `merge_owner_mismatch`.
pub fn merge_owner(conn: &Connection, ids: &[i64]) -> rusqlite::Result<Option<Owner>> {
    let mut shared: Option<Owner> = None;
    for id in ids {
        let owner = owner_of(conn, *id)?;
        match &shared {
            Some(prior) if prior != &owner => return Err(refuse("merge_owner_mismatch")),
            Some(_) => {}
            None => shared = Some(owner),
        }
    }
    Ok(shared)
}

/// The level and writer columns of a new memory, decided before the insert.
/// Only the project and workspace levels are writable yet: anything else
/// refuses as `level_unavailable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRow {
    pub level: String,
    pub owner_id: String,
    pub category_id: String,
    pub origin_profile: Option<OriginProfile>,
    pub source_ordinals_json: Option<String>,
}

impl NewRow {
    pub fn decide(
        placer: &Placer,
        project: &str,
        owner: Option<&Owner>,
        tag: &str,
    ) -> rusqlite::Result<Self> {
        let owner = owner.cloned().unwrap_or_else(|| Owner {
            kind: "project".into(),
            id: project.to_owned(),
        });
        if !matches!(owner.kind.as_str(), "project" | "workspace") {
            return Err(refuse("level_unavailable"));
        }
        let ordinals = (!placer.ordinals.is_empty()).then(|| {
            serde_json::to_string(
                &placer
                    .ordinals
                    .iter()
                    .map(|(start, end)| [*start, *end])
                    .collect::<Vec<_>>(),
            )
            .unwrap_or_default()
        });
        Ok(Self {
            level: owner.kind,
            owner_id: owner.id,
            category_id: category_id(tag, placer.authority),
            origin_profile: placer
                .authority
                .and_then(|authority| authority.profile.clone()),
            source_ordinals_json: ordinals,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::context_db::ContextDb;
    use crate::memory_context::ContextAnswer;
    use crate::memory_writes::{self, Change, Operation, Writer};

    fn database(name: &str) -> ContextDb {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ck-mc-levels-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        ContextDb::create_for_tests(&dir.join("context.db")).unwrap()
    }

    /// A context as Entorhinal's answer for a project with no domain gives
    /// it: the bundled software profile.
    fn context() -> MemoryContext {
        let records: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../testdata/entorhinal-memory-context-v1/context-project.json"
        ))
        .unwrap();
        let mut result = records[0]["reply"]["result"].clone();
        result["domain"] = serde_json::Value::Null;
        let project = serde_json::from_value(result).unwrap();
        crate::memory_profile::resolve(
            &ContextAnswer::Answer(project),
            &ContextAnswer::NotAnswering,
            &[],
        )
    }

    /// Where a memory is filed: its level, owner, writing profile and
    /// category id.
    fn placement(db: &ContextDb, id: i64) -> (String, String, Option<String>, String) {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT level, owner_id, origin_profile, category FROM memories WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
        })
    }

    #[test]
    fn a_saved_memory_is_placed_at_its_project() {
        let db = database("save");
        let context = context();
        let authority = Authority::from_context(&context).unwrap();
        let project_id = authority.project_id.clone().unwrap();
        let who = Writer {
            harness: "opencode",
            session: "s1",
            project: "pj-a",
            authority: Some(&authority),
            line: None,
        };
        let receipt = db
            .with_connection(|conn| memory_writes::save(conn, &who, "NAMING", "Call it the head."))
            .unwrap();
        let id = receipt.memory_id.unwrap();
        // The row belongs to the writer's project path, not to the project
        // id the memory context names.
        assert_ne!(project_id, "pj-a");
        assert_eq!(
            placement(&db, id),
            (
                "project".into(),
                "pj-a".into(),
                Some("@cortexkit/memory-swe".into()),
                "swe:naming".into()
            )
        );
        // Saving the same text again only bumps the seen count.
        db.with_connection(|conn| memory_writes::save(conn, &who, "NAMING", "Call it the head."))
            .unwrap();
        let rows: i64 = db.with_connection(|conn| {
            conn.query_row("SELECT count(*) FROM memories", [], |row| row.get(0))
                .unwrap()
        });
        assert_eq!(rows, 1);
    }

    /// A writer with no memory context still files its memory at its
    /// project, under the frozen category map, naming no profile.
    #[test]
    fn without_a_context_a_memory_names_no_profile() {
        let db = database("unplaced");
        let who = Writer {
            harness: "opencode",
            session: "s1",
            project: "pj-a",
            authority: None,
            line: None,
        };
        let receipt = db
            .with_connection(|conn| memory_writes::save(conn, &who, "NAMING", "No owner."))
            .unwrap();
        assert!(receipt.applied);
        assert_eq!(
            placement(&db, receipt.memory_id.unwrap()),
            ("project".into(), "pj-a".into(), None, "swe:naming".into())
        );
    }

    #[test]
    fn a_merge_of_differently_owned_memories_is_refused() {
        let db = database("merge");
        let authority = Authority::from_context(&context()).unwrap();
        let who = Writer {
            harness: "opencode",
            session: "s1",
            project: "pj-a",
            authority: Some(&authority),
            line: None,
        };
        let first = db
            .with_connection(|conn| memory_writes::save(conn, &who, "NAMING", "First name."))
            .unwrap()
            .memory_id
            .unwrap();
        let second = db
            .with_connection(|conn| memory_writes::save(conn, &who, "NAMING", "Second name."))
            .unwrap()
            .memory_id
            .unwrap();
        // The second memory is at another level.
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memories SET level = 'workspace' WHERE id = ?1",
                [second],
            )
        })
        .unwrap();
        let change = Change {
            operation: Operation::Merge,
            targets: &[(first, 1), (second, 1)],
            content: Some("One name."),
            category: None,
            reason: None,
        };
        let result = db.with_connection(|conn| memory_writes::mutate(conn, &who, &change));
        // A memory at another level is not the project's to change.
        assert!(
            matches!(
                result,
                Err(memory_writes::MutationError::Refused(memory_writes::Refused::Pending(ref reason)))
                    if reason == "target_not_owned"
            ),
            "{result:?}"
        );
        let archived: i64 = db.with_connection(|conn| {
            conn.query_row(
                "SELECT count(*) FROM memories WHERE status = 'archived'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert_eq!(archived, 0, "a refused merge changes nothing");
        // Sources that share an owner merge, and the survivor takes it.
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memories SET level = 'project' WHERE id = ?1",
                [second],
            )
        })
        .unwrap();
        let receipt = db
            .with_connection(|conn| memory_writes::mutate(conn, &who, &change))
            .unwrap();
        let survivor = receipt.memory_id.unwrap();
        assert_eq!(placement(&db, survivor).1, "pj-a");
        // merge_owner itself refuses sources at different owners.
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memories SET owner_id = 'pj-other' WHERE id = ?1",
                [second],
            )
            .unwrap();
            assert_eq!(
                refusal_code(&merge_owner(conn, &[first, second]).unwrap_err()).as_deref(),
                Some("merge_owner_mismatch")
            );
        });
    }

    #[test]
    fn a_refused_profile_names_no_writer() {
        let mut context = context();
        context.profile.state = "conflict".into();
        let authority = Authority::from_context(&context).unwrap();
        assert!(authority.profile.is_none());
        // Without a frozen tag-to-id lookup a refused choice still gives an
        // authority, so its writes are refused instead of falling back to
        // the bundled coding categories.
        context.category_ids = None;
        let refused = Authority::from_context(&context).unwrap();
        assert!(refused.categories.refused().is_some());
        assert!(refused.profile.is_none());
        // A context whose choice was not refused, without the lookup,
        // leaves writes unplaced.
        context.profile.state = "resolved".into();
        assert!(Authority::from_context(&context).is_none());
    }
}
