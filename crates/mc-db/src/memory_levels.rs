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

const AGENT_STAGE_PREFIX: &str = "agent:";

/// First-turn send records for chats that cannot extract facts for any owner.
pub const SUMMARY_ONLY_STAGE_KEY: &str = "summary:no-owner";

/// Summary staging predates agent memory and requires a project key. Keep
/// agent work in a separate namespace; only verified fleet placement, never
/// this key, authorizes reads or writes for the agent.
pub fn agent_staging_key(agent: &str) -> String {
    format!("{AGENT_STAGE_PREFIX}{agent}")
}

pub fn is_agent_staging_key(key: &str) -> bool {
    key.starts_with(AGENT_STAGE_PREFIX)
}

/// Neither kind of staging key names a project.
pub fn is_reserved_project_key(key: &str) -> bool {
    key == SUMMARY_ONLY_STAGE_KEY || is_agent_staging_key(key)
}

pub(crate) fn require_fact_scope(key: &str) -> rusqlite::Result<()> {
    if key == SUMMARY_ONLY_STAGE_KEY {
        return Err(rusqlite::Error::InvalidParameterName(key.to_owned()));
    }
    Ok(())
}

/// Whether the store holds a memory or a note of the project, whatever its
/// status. An import brings both before a chat of the project is set up here,
/// and the person's other computers share memories. An agent's staged work is
/// stored like a project's, but is none.
pub fn holds_project(conn: &rusqlite::Connection, project: &str) -> rusqlite::Result<bool> {
    if is_reserved_project_key(project) {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM memories WHERE level = 'project' AND owner_id = ?1)
             OR EXISTS(SELECT 1 FROM notes WHERE project_path = ?1)",
        [project],
        |row| row.get(0),
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginProfile {
    pub name: String,
    pub version: String,
    pub digest: String,
}

/// What a session's writes record about who wrote a memory, taken from its
/// memory context once. `None` only when the context has no frozen
/// tag-to-id lookup (`category_ids`), as contexts stored by older builds
/// don't, and its categories are the bundled coding pack's: such a session
/// writes exactly as one without a memory context, unplaced. Any other
/// context gives an authority, so its writes take the session's own
/// categories, and a session that may not write is refused whatever shape
/// its stored context has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority {
    pub project_id: Option<String>,
    pub(crate) agent_id: Option<String>,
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
    #[cfg(any(test, feature = "test-support"))]
    pub fn workspace_fixture(
        project: &str,
        workspace: &str,
        category_ids: BTreeMap<String, String>,
        category_levels: BTreeMap<String, Vec<String>>,
    ) -> Self {
        Self {
            agent_id: None,
            project_id: Some(project.into()),
            workspace_id: Some(workspace.into()),
            profile: None,
            state: "resolved".into(),
            snapshot_digest: None,
            category_ids,
            category_levels,
            categories: Categories::bundled().clone(),
        }
    }

    pub fn from_context(context: &MemoryContext) -> Option<Self> {
        let categories = Categories::of_context(context);
        let category_ids = match context.category_ids.clone() {
            Some(ids) => ids,
            // Without an authority a write takes the bundled coding
            // profile's categories, which only a session whose categories
            // are those may do. A new row takes its id from the categories,
            // never from this lookup, so an empty one only leaves the
            // session's older rows unmatched by tag.
            None if categories.refused().is_some() || &categories != Categories::bundled() => {
                BTreeMap::new()
            }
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
            agent_id: context
                .workspace_head
                .as_ref()
                .map(|head| head.agent.clone()),
            workspace_id: context
                .workspace_head
                .as_ref()
                .map(|head| head.workspace.clone())
                .or_else(|| context.workspace_id.clone()),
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

    /// Whether a fact about the person may be left for the review of the
    /// user profile. The review shows a fact to the chats of the pack it came
    /// from. Until Entorhinal has answered once, the session works under the
    /// coding pack without knowing its project's own, so a private pack's
    /// fact would count as the coding pack's, which every pack may read.
    pub fn may_observe(&self) -> bool {
        self.state != "entorhinal_not_answering"
    }

    pub fn own_agent(&self) -> Option<&str> {
        self.agent_id
            .as_deref()
            .filter(|_| self.project_id.is_none())
    }

    pub fn staged_agent(&self, key: &str) -> Option<&str> {
        self.own_agent()
            .filter(|agent| agent_staging_key(agent) == key)
    }
}

pub fn default_owner(project: &str, agent: Option<&str>) -> Owner {
    match agent {
        Some(agent) => Owner {
            kind: "agent".into(),
            id: agent.into(),
        },
        None => Owner {
            kind: "project".into(),
            id: project.into(),
        },
    }
}

/// The memory categories a writer with `authority` files under: the view
/// its session built when its memory context was set, or the bundled coding
/// profile's for a session without a memory context (or with one that gave
/// no authority, whose categories are those).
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

/// A write refused before it changed anything, as `code`.
pub(crate) fn refuse(code: &str) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(code.to_owned())))
}

/// The refusal code a write here fails with, when its error carries one.
pub fn refusal_code(error: &rusqlite::Error) -> Option<String> {
    match error {
        rusqlite::Error::ToSqlConversionFailure(inner) => Some(inner.to_string()),
        _ => None,
    }
}

/// The category id rows that already exist under a tag are stored under:
/// the id the session's memory context froze for it (`category_ids`), or,
/// for a tag that lookup lacks (an older name) or a writer with no memory
/// context, the id the store upgrade froze for it; `mc:unmapped` for a tag
/// neither knows. This is the persisted id lookup, for reading and editing
/// stored rows. A new row never takes its id from it: see [`new_row_id`].
pub fn category_id(tag: &str, authority: Option<&Authority>) -> String {
    authority
        .and_then(|authority| authority.category_ids.get(tag))
        .cloned()
        .unwrap_or_else(|| crate::context_migrations::frozen_category_id(tag).to_owned())
}

/// The id a newly authored memory under `tag` is filed under: the one the
/// writer's categories give the fact category written under that tag.
/// `None` when they declare no such fact category, or when the session may
/// not write memories at all: no newly authored row may be written then. The
/// writer's categories are the single source here, the same view the
/// session's head, prompts and second turn use, so a tag the session shows
/// as its own is never filed under another pack's id or under `mc:unmapped`.
/// A row that replaces stored rows (a merge, or the summarizer's
/// replacement of a memory) is not newly authored: unless the call names a
/// category, which must be one of the session's, it stays filed where its
/// sources were, the legacy `mc:unmapped` id included
/// ([`NewRow::replacing`]). Such a row keeps that id until an update or a
/// merge names a category for it.
pub fn new_row_id<'a>(tag: &str, authority: Option<&'a Authority>) -> Option<&'a str> {
    let categories = categories(authority);
    if categories.refused().is_some() {
        return None;
    }
    categories.fact(tag).map(|category| category.id.as_str())
}

/// The refusal code of a new row under a tag its writer's categories don't
/// let it write (see [`new_row_id`]).
pub const NOT_DECLARED: &str = "category_not_declared";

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
    /// When the memory stops being shown, which the insert writes.
    pub expiry: Expiry,
}

/// When a local memory stops being shown. Every writer of a new row
/// decides it here, so each takes its category's default unless the row
/// replaces others, and so does every merge that keeps one of its sources
/// ([`Self::write`]). A row received from another computer, or moved by a
/// store upgrade, is not a new row: it keeps the date it carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Expiry {
    /// It is shown for good.
    #[default]
    Never,
    /// It ends this many milliseconds after it is written: its category's
    /// default.
    After(i64),
    /// It ends at this time (milliseconds since the epoch).
    At(i64),
}

impl Expiry {
    /// The default of a new row under `tag` in the profile whose
    /// `categories` write it: the category's `retention.category_ttl_ms`,
    /// else the profile's `default_ttl_ms`, else none.
    pub fn of_category(categories: &Categories, tag: &str) -> Self {
        categories
            .get(tag)
            .and_then(|category| category.ttl_ms)
            .map_or(Self::Never, Self::After)
    }

    /// A row that stands for rows that end at `ends`: the latest of them,
    /// and none when any of them has none. It neither outlives what it
    /// stands for nor makes a permanent memory end. It is either a new row,
    /// or the source of a merge that stays with its own or a new text. The
    /// memory tool's merge and curate's make both kinds, and curate's split
    /// makes new rows. The keeper's merge, the summarizer's, and the one that
    /// joins two copies of a memory when projects are joined or imported
    /// always keep a source. No coding category has a default end, but
    /// a coding row can still carry one (a date its text states, or one
    /// received from another computer), so for coding rows too the row that
    /// replaces it keeps that end.
    pub fn replacing(ends: impl IntoIterator<Item = Option<i64>>) -> Self {
        let mut latest = None;
        for end in ends {
            let Some(end) = end else {
                return Self::Never;
            };
            latest = Some(latest.map_or(end, |at: i64| at.max(end)));
        }
        latest.map_or(Self::Never, Self::At)
    }

    /// [`Self::replacing`] the stored rows `ids`.
    pub fn replacing_rows(conn: &Connection, ids: &[i64]) -> rusqlite::Result<Self> {
        let mut ends = Vec::with_capacity(ids.len());
        for id in ids {
            ends.push(conn.query_row(
                "SELECT expires_at FROM memories WHERE id = ?1",
                [id],
                |row| row.get::<_, Option<i64>>(0),
            )?);
        }
        Ok(Self::replacing(ends))
    }

    /// Give stored row `id` this end. A merge that keeps one of its sources
    /// calls it with what [`Self::replacing_rows`] gives for all of them,
    /// inside the change its undo history records, so an undo brings the old
    /// end back.
    pub fn write(self, conn: &Connection, id: i64) -> rusqlite::Result<()> {
        conn.execute(
            "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
            rusqlite::params![id, self.at(crate::memory_writes::now_ms())],
        )?;
        Ok(())
    }

    /// The `expires_at` of a row written at `written`.
    pub fn at(self, written: i64) -> Option<i64> {
        match self {
            Self::Never => None,
            Self::After(ttl) => Some(written + ttl),
            Self::At(at) => Some(at),
        }
    }
}

impl NewRow {
    /// A new row under `tag`, written by `placer`: filed under the id its
    /// writer's categories give the tag ([`new_row_id`]), with the expiry that
    /// category sets. Refused as [`NOT_DECLARED`] when they give none, so a
    /// new row is never filed under an id the session's categories don't
    /// declare.
    pub fn decide(
        placer: &Placer,
        project: &str,
        owner: Option<&Owner>,
        tag: &str,
    ) -> rusqlite::Result<Self> {
        // The level is refused first, as it always was.
        let mut row = Self::filed(
            placer,
            project,
            owner,
            String::new(),
            Expiry::of_category(categories(placer.authority), tag),
        )?;
        row.category_id = new_row_id(tag, placer.authority)
            .ok_or_else(|| refuse(NOT_DECLARED))?
            .to_owned();
        Ok(row)
    }

    /// A new row that takes the place of stored rows, filed under
    /// `category_id`: the sources' id when the caller names no category, so
    /// it stays filed where they were whatever the writer's categories are
    /// (the legacy `mc:unmapped` id of rows the store upgrade could not
    /// place included), or the id the session's categories give a category
    /// the caller named. It ends at `expiry`, which the caller works out from
    /// the rows it replaces. Only a newly authored row must take its id from
    /// the session's categories ([`Self::decide`]).
    pub fn replacing(
        placer: &Placer,
        project: &str,
        owner: Option<&Owner>,
        category_id: String,
        expiry: Expiry,
    ) -> rusqlite::Result<Self> {
        Self::filed(placer, project, owner, category_id, expiry)
    }

    fn filed(
        placer: &Placer,
        project: &str,
        owner: Option<&Owner>,
        category_id: String,
        expiry: Expiry,
    ) -> rusqlite::Result<Self> {
        let agent = placer.authority.and_then(Authority::own_agent);
        let owner = owner
            .cloned()
            .unwrap_or_else(|| default_owner(project, agent));
        let allowed = match owner.kind.as_str() {
            "project" => !is_reserved_project_key(&owner.id),
            "workspace" => true,
            "agent" => agent == Some(owner.id.as_str()),
            _ => false,
        };
        if !allowed {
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
            category_id,
            origin_profile: placer
                .authority
                .and_then(|authority| authority.profile.clone()),
            source_ordinals_json: ordinals,
            expiry,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::context_db::ContextDb;
    use crate::memory_profile::ContextAnswer;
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
            "../../mc-module/testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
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
    /// project, under the id the store upgrade froze for its tag, naming no
    /// profile.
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

    /// The bundled coding pack gives no category an end, so a coding
    /// session's saves never end, whichever category they are under.
    #[test]
    fn no_coding_category_ends_and_no_coding_save_gets_an_end() {
        let categories = crate::memory_categories::Categories::bundled();
        assert!(categories.all().all(|category| category.ttl_ms.is_none()));
        let db = database("coding-ends");
        let authority = Authority::from_context(&context()).unwrap();
        let who = Writer {
            harness: "opencode",
            session: "s1",
            project: "pj-a",
            authority: Some(&authority),
            line: None,
        };
        let mut saved = 0;
        for category in categories.facts() {
            let content = format!("A {} memory.", category.id);
            let receipt = db
                .with_connection(|conn| memory_writes::save(conn, &who, &category.tag, &content))
                .unwrap();
            assert!(receipt.inserted, "{}", category.tag);
            saved += 1;
        }
        assert!(saved > 0);
        let ended: i64 = db.with_connection(|conn| {
            conn.query_row(
                "SELECT count(*) FROM memories WHERE expires_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert_eq!(ended, 0);
    }

    #[test]
    fn a_replacement_ends_with_the_last_of_what_it_replaces() {
        assert_eq!(
            Expiry::replacing([Some(5), Some(9), Some(7)]),
            Expiry::At(9)
        );
        assert_eq!(Expiry::replacing([Some(5), None]), Expiry::Never);
        assert_eq!(Expiry::replacing([]), Expiry::Never);
        assert_eq!(Expiry::After(10).at(100), Some(110));
        assert_eq!(Expiry::At(10).at(100), Some(10));
        assert_eq!(Expiry::Never.at(100), None);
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
