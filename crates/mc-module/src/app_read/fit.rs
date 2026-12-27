//! A read-only run of the memory selection that a rebuild of the history head
//! (a fold) makes, for a limit the caller names. The app-read replica
//! captures the inputs. The fit workers read the store and run the selection.

use super::pages::{self, Keyset, Page, PageKey};
use super::*;
use crate::count::Counter;
use crate::head_memories;
use crate::memory_categories::Categories;
use crate::memory_profile::MemoryContext;
use crate::memory_render::{self, Candidate, Level, Ranked};
use crate::store::Store;
use rusqlite::types::Value as Sql;
use rusqlite::OptionalExtension;

mod lane;
#[cfg(test)]
mod measure_tests;
#[cfg(test)]
pub(super) use lane::HoldRank;
#[cfg(test)]
pub(crate) use lane::Probe;
pub(super) use lane::{pending, Lane, Reply};

pub(crate) const METHOD: &str = "memories.fit";
pub(super) const ALLOWED: &[&str] = &["project", "budget_tokens", "session", "cursor", "limit"];

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Shape {
    project: String,
    workspace: Option<String>,
    pack: Option<String>,
    // Estimated models share the estimator; exact models share a vocabulary.
    family: Option<String>,
}

impl Shape {
    fn reads(&self, change: &Change) -> bool {
        match change {
            Change::Memories { level, owner } => match level.as_str() {
                "project" => owner == &self.project,
                "workspace" => self.workspace.as_ref() == Some(owner),
                "global" => owner == "self",
                _ => false,
            },
            _ => false,
        }
    }
}

struct Request {
    project: String,
    session: Option<SessionRef>,
    context: Option<MemoryContext>,
    model: Option<Arc<str>>,
    counter: Counter,
    memory: bool,
    mural: Mural,
    chosen_at_ms: Option<i64>,
    tokens: u64,
    source: &'static str,
    profile_tokens: u64,
    limit: usize,
    keyset: Keyset,
    after: Option<Cursor>,
}

struct Cursor {
    offset: usize,
    digest: String,
}

impl Cursor {
    fn parse(key: &PageKey) -> Result<Self, Refusal> {
        let [Sql::Integer(offset), Sql::Text(digest)] = key.columns.as_slice() else {
            return Err(pages::bad_cursor());
        };
        let offset = usize::try_from(*offset)
            .ok()
            .filter(|offset| *offset > 0)
            .ok_or_else(pages::bad_cursor)?;
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(pages::bad_cursor());
        }
        Ok(Self {
            offset,
            digest: digest.clone(),
        })
    }
}

#[derive(Clone, Copy)]
enum Mural {
    Off,
    ModelUnknown,
    ModelWithoutImages,
    Drawn,
}

impl Mural {
    fn plans(self) -> bool {
        matches!(self, Self::Drawn | Self::ModelUnknown)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ModelUnknown => "model_unknown",
            Self::ModelWithoutImages => "model_without_images",
            Self::Drawn => "drawn",
        }
    }
}

struct SessionInputs {
    model: Option<Arc<str>>,
    counter: Counter,
    accepts_images: Option<bool>,
    chosen_at_ms: Option<i64>,
}

struct Capture {
    project: String,
    root: Option<String>,
    config: Arc<crate::config::Config>,
    packs: Arc<crate::memory_profile::Loader>,
    session: Option<SessionRef>,
    session_inputs: Option<SessionInputs>,
    project_sessions: Option<Arc<HashSet<SessionRef>>>,
    budget: Option<u64>,
    limit: usize,
    after: Option<(PageKey, Cursor)>,
}

impl Replica {
    pub(super) fn fit(&mut self, params: &Value, lane: &Lane, reply: Reply) {
        if !reply.waiting() {
            return;
        }
        match self.fit_inputs(params) {
            Ok(request) => lane.submit(request, reply),
            Err(error) => reply.finish(Err(error)),
        }
    }

    fn fit_inputs(&mut self, params: &Value) -> Result<Capture, Refusal> {
        let p = Self::read_params(METHOD, params)?;
        let project = string(p, "project")?;
        if !self.apps.knows(project) {
            return Err(pages::project_unknown(project));
        }
        let session = p
            .get("session")
            .filter(|v| !v.is_null())
            .map(session)
            .transpose()?;
        if let Some(key) = &session {
            self.identity(key)?;
            if !self.apps.projects[project].sessions.contains(key)
                || !self
                    .preset(key)
                    .as_deref()
                    .and_then(crate::preset::features)
                    .is_some_and(|features| features.summarizer)
            {
                return Err(invalid("session"));
            }
        }
        let budget = p
            .get("budget_tokens")
            .map(|value| {
                value
                    .as_u64()
                    .filter(|n| (500..=u64::from(u32::MAX)).contains(n))
                    .ok_or_else(|| invalid("budget_tokens"))
            })
            .transpose()?;
        let limit = pages::limit(p, 200)?;
        let after = Keyset::parse(p, METHOD, "is")?
            .map(|key| Cursor::parse(&key).map(|cursor| (key, cursor)))
            .transpose()?;
        let session_inputs = session
            .as_ref()
            .map(|key| self.fit_session_inputs(key))
            .transpose()?;
        let project_sessions = session
            .is_none()
            .then(|| self.apps.projects[project].sessions.clone());
        Ok(Capture {
            project: project.into(),
            root: self.apps.projects[project].root.clone(),
            config: self
                .apps
                .attached
                .as_ref()
                .ok_or_else(pages::store_unavailable)?
                .config
                .clone(),
            session,
            packs: self.packs.clone(),
            session_inputs,
            project_sessions,
            budget,
            limit,
            after,
        })
    }
}

impl Capture {
    fn context(&self, conn: &Connection) -> rusqlite::Result<Option<MemoryContext>> {
        if let Some(session) = &self.session {
            return Ok(self.with_loaded(Store::memory_context_in(conn, session)));
        }
        let Some(members) = self
            .project_sessions
            .as_ref()
            .filter(|keys| !keys.is_empty())
        else {
            return Ok(None);
        };
        // The newest context is the last inserted row among the project's
        // known sessions. Setup may move a session to a different project
        // without changing the saved context's project id.
        let mut query = conn.prepare_cached(
            "SELECT runner, harness, session, context FROM memory_contexts ORDER BY rowid DESC",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let key = SessionRef::new(
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            );
            if members.contains(&key) {
                let text: String = row.get(3)?;
                return Ok(self.with_loaded(serde_json::from_str(&text).ok()));
            }
        }
        Ok(None)
    }

    fn with_loaded(&self, mut context: Option<MemoryContext>) -> Option<MemoryContext> {
        if let Some(context) = &mut context {
            crate::memory_profile::project::attach_loaded(context, &self.packs);
        }
        context
    }

    fn request(
        self,
        settings: &crate::pass::Settings,
        project_consulted: bool,
        store: Option<&Connection>,
    ) -> Result<Request, Refusal> {
        let budget = self.budget;
        let source = if budget.is_some() {
            "override"
        } else if project_consulted {
            "setting"
        } else {
            "setting_without_project_folder"
        };
        let tokens = budget.unwrap_or(settings.memory_budget_tokens);
        let keyset = Keyset::new(METHOD, &json!([self.project, budget, self.session, tokens]));
        if let Some((key, _)) = &self.after {
            keyset.check(key)?;
        }
        let context = if settings.memory_enabled {
            store
                .map(|conn| self.context(conn))
                .transpose()
                .map_err(pages::memory_store_error)?
                .flatten()
        } else {
            None
        };
        let Self {
            project,
            session,
            session_inputs,
            limit,
            after,
            ..
        } = self;
        let mural = if !settings.memory_enabled || !settings.mural_enabled {
            Mural::Off
        } else if let Some(inputs) = &session_inputs {
            if inputs.accepts_images == Some(true) {
                Mural::Drawn
            } else {
                Mural::ModelWithoutImages
            }
        } else {
            Mural::ModelUnknown
        };
        let (model, counter, chosen_at_ms) = session_inputs.map_or_else(
            || (None, Counter::for_model(None), None),
            |inputs| (inputs.model, inputs.counter, inputs.chosen_at_ms),
        );
        Ok(Request {
            project,
            session,
            context,
            model,
            counter,
            memory: settings.memory_enabled,
            mural,
            chosen_at_ms,
            tokens,
            source,
            profile_tokens: settings.profile_budget_tokens,
            limit,
            keyset,
            after: after.map(|(_, cursor)| cursor),
        })
    }
}

impl Replica {
    fn fit_session_inputs(&self, key: &SessionRef) -> Result<SessionInputs, Refusal> {
        if let Some(state) = self.heads.get(key).filter(|state| state.model.is_some()) {
            return Ok(SessionInputs {
                model: state.model.clone(),
                counter: state
                    .counter
                    .unwrap_or_else(|| Counter::for_model(state.model.as_deref())),
                accepts_images: state.accepts_images,
                chosen_at_ms: state.chosen_at_ms(),
            });
        }
        let unavailable = || causes::attach(pages::store_unavailable(), causes::chats_unreadable());
        let conn = self.store.as_ref().ok_or_else(unavailable)?;
        let saved: Option<(Option<String>, Option<i64>)> = conn.query_row(
            "SELECT json_extract(state,'$.compaction[1]'), json_extract(state,'$.baseline.chosen_at_ms')
               FROM sessions WHERE runner=?1 AND harness=?2 AND session=?3",
            params![key.runner, key.harness, key.session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(|error| causes::attach(pages::store_error(error), causes::chats_unreadable()))?;
        let (conditions, chosen_at_ms) = saved.unwrap_or_default();
        let conditions: Option<cortexkit_role_compaction::notice::Conditions> = conditions
            .map(|text| serde_json::from_str(&text).map_err(|_| unavailable()))
            .transpose()?;
        let model: Option<Arc<str>> = conditions.as_ref().map(|conditions| {
            format!("{}/{}", conditions.model.provider, conditions.model.model).into()
        });
        Ok(SessionInputs {
            counter: Counter::for_model(model.as_deref()),
            model,
            accepts_images: conditions.and_then(|conditions| conditions.accepts_images),
            chosen_at_ms,
        })
    }
}

impl Request {
    fn shape(&self) -> Shape {
        Shape {
            project: self.project.clone(),
            workspace: self.context.as_ref().and_then(|c| c.workspace_id.clone()),
            pack: self
                .context
                .as_ref()
                .and_then(|c| c.profile.digest.clone().or_else(|| c.profile.name.clone())),
            family: self.counter.family().map(|family| format!("{family:?}")),
        }
    }

    fn answer(&self, ranked: Option<&Stage>, now: u64) -> Result<Value, Refusal> {
        let pool = head_memories::budget(self.tokens, self.profile_tokens);
        let minimum = &pool.level_minimum_tokens;
        let mut page = Page::new(self.limit);
        let mut shown_count = 0;
        let mut left_out_count = 0;
        let mut mural_count = 0;
        let mut hidden_count = 0;
        let mut used = [0; 4];
        let as_of_ms = if let Some(stage) = ranked {
            let rows = || stage.ranked.rows(&stage.candidates);
            let filled = memory_render::fill_ranked(rows(), &pool);
            used = filled.charged;
            let shown: HashSet<_> = filled.selection.ids.into_iter().collect();
            let drawn: HashSet<_> = if self.mural.plans() {
                let entries: Vec<_> = stage
                    .mural
                    .iter()
                    .filter(|entry| !shown.contains(&entry.id))
                    .cloned()
                    .collect();
                crate::mural::plan_entries(&entries)
                    .map(|plan| plan.rendered_ids)
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
            } else {
                HashSet::new()
            };
            let mut digest = Sha256::new();
            digest.update(stage.content_digest);
            for candidate in rows() {
                let state = State::of(candidate.id, &shown, &drawn);
                digest.update([state as u8]);
                match state {
                    State::Shown => shown_count += 1,
                    State::LeftOut => left_out_count += 1,
                    State::OnMural => mural_count += 1,
                }
            }
            let digest = format!("{:x}", digest.finalize());
            let offset = match &self.after {
                Some(cursor)
                    if cursor.digest == digest
                        && cursor.offset < shown_count + left_out_count + mural_count =>
                {
                    cursor.offset
                }
                Some(_) => return Err(pages::bad_cursor()),
                None => 0,
            };
            for (index, candidate) in rows().enumerate().skip(offset) {
                let state = State::of(candidate.id, &shown, &drawn);
                let row = json!({
                    "id": candidate.id,
                    "level": level_name(candidate.level),
                    "category": candidate.category,
                    "text": stage.text[&candidate.id],
                    "importance": candidate.importance,
                    "tokens": candidate.line_tokens,
                    "state": state.as_str(),
                });
                let key = vec![Sql::Integer((index + 1) as i64), Sql::Text(digest.clone())];
                if !page.push(row, key)? {
                    break;
                }
            }
            hidden_count = stage.not_live + stage.ranked.hidden.len() as u64;
            stage.as_of_ms
        } else {
            if self.after.is_some() {
                return Err(pages::bad_cursor());
            }
            now
        };
        let mut page = page.finish(&self.keyset, "candidates");
        Ok(json!({
            "schema": 1,
            "op": METHOD,
            "as_of_ms": as_of_ms,
            "project": self.project,
            "session": self.session,
            "memory": if self.memory { "on" } else { "off" },
            "limit": {"tokens": self.tokens, "source": self.source},
            "tokenizer": {"kind": if self.counter.family().is_some() { "exact" } else { "estimate" }, "model": self.model.as_deref()},
            "pool": {
                "total_tokens": pool.total_tokens,
                "profile_fixed_tokens": self.profile_tokens,
                "minimum_tokens": {"global": minimum[&Level::Global], "workspace": minimum[&Level::Workspace], "project": minimum[&Level::Project]},
                "updates_allowance_tokens": crate::summary::head::updates_allowance_tokens(pool.total_tokens),
            },
            "used_tokens": {"global": used[Level::Global as usize], "workspace": used[Level::Workspace as usize], "project": used[Level::Project as usize], "total": used.iter().sum::<u64>()},
            "counts": {"shown": shown_count, "left_out": left_out_count, "on_mural": mural_count, "hidden": hidden_count},
            "mural": self.mural.as_str(),
            "current": self.session.as_ref().map(|_| json!({"chosen_at_ms": self.chosen_at_ms})),
            "candidates": page["candidates"].take(),
            "next": page["next"].take(),
        }))
    }
}

fn level_name(level: Level) -> &'static str {
    match level {
        Level::Global => "global",
        Level::Workspace => "workspace",
        Level::Project => "project",
        Level::Agent => "agent",
    }
}

#[derive(Clone, Copy)]
enum State {
    Shown,
    LeftOut,
    OnMural,
}

impl State {
    fn of(id: i64, shown: &HashSet<i64>, mural: &HashSet<i64>) -> Self {
        if shown.contains(&id) {
            Self::Shown
        } else if mural.contains(&id) {
            Self::OnMural
        } else {
            Self::LeftOut
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Shown => "shown",
            Self::LeftOut => "left_out",
            Self::OnMural => "on_mural",
        }
    }
}

struct Stage {
    as_of_ms: u64,
    content_digest: [u8; 32],
    candidates: Vec<Candidate>,
    ranked: Ranked,
    text: HashMap<i64, String>,
    not_live: u64,
    mural: Vec<crate::mural::Entry>,
}

struct StoredRows {
    rows: Vec<head_memories::Row>,
    not_live: u64,
    cues: HashMap<i64, crate::mural::Cue>,
}

impl StoredRows {
    fn read(path: &std::path::Path, shape: &Shape, at: i64) -> rusqlite::Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::ZERO)?;
        let tx = conn.unchecked_transaction()?;
        let rows =
            head_memories::read_rows(&tx, Some(&shape.project), shape.workspace.as_deref(), at)?;
        let not_live =
            head_memories::count_not_live(&tx, &shape.project, shape.workspace.as_deref(), at)?;
        let ids: Vec<_> = rows
            .iter()
            .filter(|row| row.level == "project")
            .map(|row| row.id)
            .collect();
        let mut cues = crate::mural::read_cues(&tx, &ids)?;
        cues.retain(|_, cue| cue.text.is_some() && cue.hash.is_some());
        tx.commit()?;
        Ok(Self {
            rows,
            not_live,
            cues,
        })
    }

    fn rank(
        self,
        context: Option<&MemoryContext>,
        counter: Counter,
        at: u64,
        mut wanted: impl FnMut() -> bool,
    ) -> Option<Stage> {
        let classes = head_memories::classes_for(context);
        let candidates =
            head_memories::candidates_while(&self.rows, &classes, counter, &mut wanted)?;
        if !wanted() {
            return None;
        }
        let ranked =
            memory_render::rank_candidates(&candidates, head_memories::HALF_LIFE_MS, at as i64);
        let mut mural = Vec::new();
        if !self.cues.is_empty() {
            let project_rows: Vec<_> = self
                .rows
                .iter()
                .filter(|row| row.level == "project")
                .map(head_memories::Row::stored)
                .collect();
            let categories = context
                .map(Categories::of_context)
                .unwrap_or_else(|| Categories::bundled().clone());
            mural = crate::mural::covered_entries(&project_rows, &self.cues, None, &categories);
            mural.retain(|entry| ranked.hidden.binary_search(&entry.id).is_err());
        }
        let text: HashMap<_, _> = self
            .rows
            .into_iter()
            .map(|row| (row.id, row.content))
            .collect();
        // A recount can continue an old page if its visible rows are the
        // same. Hash the row data here so a new limit only hashes its states.
        let mut digest = Sha256::new();
        digest.update((self.not_live + ranked.hidden.len() as u64).to_be_bytes());
        for row in ranked.rows(&candidates) {
            digest.update(row.id.to_be_bytes());
            digest.update([row.level as u8, u8::from(row.importance.is_some())]);
            digest.update(row.importance.unwrap_or_default().to_be_bytes());
            digest.update(row.line_tokens.to_be_bytes());
            for value in [&row.category, &text[&row.id]] {
                digest.update((value.len() as u64).to_be_bytes());
                digest.update(value.as_bytes());
            }
        }
        Some(Stage {
            as_of_ms: at,
            content_digest: digest.finalize().into(),
            candidates,
            ranked,
            text,
            not_live: self.not_live,
            mural,
        })
    }
}
