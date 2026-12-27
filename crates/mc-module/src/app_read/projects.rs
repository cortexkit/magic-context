//! `projects.list`: the projects that have memories or notes in this store.
//!
//! What a project left here outlives the project, and then nothing else names
//! it. The store doesn't know which projects still exist: the reader compares
//! the list with the projects it knows.

use std::collections::BTreeMap;

use super::*;

#[derive(Default)]
struct Held {
    active: i64,
    permanent: i64,
    archived: i64,
    notes: i64,
    changed_at: i64,
}

impl Replica {
    /// `projects.list {}`: every project with a memory or a note, the one
    /// changed last first. The notes are those that `notes.page` lists for
    /// it. Rows under the plugin's old project keys and an agent's staged
    /// work belong to no project.
    pub(super) fn projects_list(&self) -> Result<Value, Refusal> {
        let conn = self
            .context()?
            .unchecked_transaction()
            .map_err(pages::memory_store_error)?;
        let mut projects: BTreeMap<String, Held> = BTreeMap::new();
        let memories: Vec<(String, String, i64, i64)> = conn
            .prepare(
                "SELECT owner_id, COALESCE(status, 'active'), COUNT(*), MAX(updated_at)
                   FROM memories WHERE level = 'project' AND owner_id GLOB 'pj-*' GROUP BY 1, 2",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect()
            })
            .map_err(pages::memory_store_error)?;
        for (project, status, count, changed) in memories {
            let of_status: fn(&mut Held) -> &mut i64 = match status.as_str() {
                "active" => |held| &mut held.active,
                "permanent" => |held| &mut held.permanent,
                "archived" => |held| &mut held.archived,
                _ => continue,
            };
            let held = projects.entry(project).or_default();
            *of_status(held) = count;
            held.changed_at = held.changed_at.max(changed);
        }
        let with_notes: Vec<String> = conn
            .prepare("SELECT DISTINCT project_path FROM notes WHERE project_path GLOB 'pj-*'")
            .and_then(|mut statement| statement.query_map([], |row| row.get(0))?.collect())
            .map_err(pages::store_error)?;
        for project in with_notes {
            let (listed, binds) = self.listed_notes(&project, false);
            let (count, changed): (i64, Option<i64>) = conn
                .query_row(
                    &format!("SELECT COUNT(*), MAX(updated_at) FROM notes WHERE {listed}"),
                    rusqlite::params_from_iter(binds),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(pages::store_error)?;
            // A move can hold every note the project has.
            let Some(changed) = changed else {
                continue;
            };
            let held = projects.entry(project).or_default();
            held.notes = count;
            held.changed_at = held.changed_at.max(changed);
        }
        let mut projects: Vec<_> = projects.into_iter().collect();
        projects.sort_by_key(|(_, held)| std::cmp::Reverse(held.changed_at));
        let projects: Vec<Value> = projects
            .into_iter()
            .map(|(project, held)| {
                json!({
                    "project": project,
                    "memories": {
                        "active": held.active,
                        "permanent": held.permanent,
                        "archived": held.archived,
                    },
                    "notes": held.notes,
                    "changed_at": held.changed_at,
                })
            })
            .collect();
        Ok(json!({"projects": projects}))
    }
}
