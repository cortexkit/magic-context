//! Read the checkout authority for maintenance independently of chat folders.

use super::{read_one, ContextAnswer, Request, SessionRef};
use crate::client::RunnerClient;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    project_id: String,
    #[serde(default)]
    rootless: bool,
    root_records: Option<Vec<RootRecord>>,
}

#[derive(Debug, Deserialize)]
struct RootRecord {
    root: String,
    approval: RootApproval,
}

#[derive(Debug, Deserialize)]
struct RootApproval {
    state: String,
}

#[derive(Debug, Deserialize)]
struct Enumeration {
    generation: u64,
    projects: Vec<Project>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RegisteredRoots {
    generation: u64,
    projects: BTreeMap<String, Vec<String>>,
}

impl RegisteredRoots {
    /// Also includes managed projects without an approved checkout.
    pub fn contains_project(&self, project: &str) -> bool {
        self.projects.contains_key(project)
    }

    pub fn for_project(&self, project: &str) -> &[String] {
        self.projects.get(project).map_or(&[], Vec::as_slice)
    }
}

/// A fresh read each round is also safe across registry restarts, where
/// generation numbers can repeat. Never retain the last successful answer
/// as checkout authority when a new read does not answer.
pub async fn read<C: RunnerClient>(client: &C) -> Result<RegisteredRoots, String> {
    let identity = SessionRef::new("magic-context", "magic-context", "dreamer-project-registry");
    match read_one(
        client,
        &identity,
        Request::new("enumerate", json!({})),
        decode,
    )
    .await
    {
        ContextAnswer::Answer(roots) => Ok(roots),
        ContextAnswer::Refused { code, .. } => Err(format!(
            "Fonsos and Projects refused to list registered folders ({code:?})"
        )),
        ContextAnswer::NotAnswering => {
            Err("Fonsos and Projects did not answer for registered folders".into())
        }
    }
}

fn decode(bytes: &[u8]) -> ContextAnswer<RegisteredRoots> {
    // Enumerate has fields unrelated to checkout authority. Require the
    // fields that establish approval, but neither use nor validate the rest.
    #[derive(Deserialize)]
    struct Reply {
        result: Enumeration,
    }
    let Ok(Reply { result }) = serde_json::from_slice(bytes) else {
        return ContextAnswer::NotAnswering;
    };
    let mut projects = BTreeMap::new();
    for project in result.projects {
        let Some(records) = project
            .root_records
            .or_else(|| project.rootless.then(Vec::new))
        else {
            return ContextAnswer::NotAnswering;
        };
        let mut roots = BTreeSet::new();
        for record in records {
            if record.approval.state == "approved" {
                if project.rootless || !Path::new(&record.root).is_absolute() {
                    return ContextAnswer::NotAnswering;
                }
                roots.insert(record.root);
            }
        }
        if projects
            .insert(project.project_id, roots.into_iter().collect())
            .is_some()
        {
            return ContextAnswer::NotAnswering;
        }
    }
    ContextAnswer::Answer(RegisteredRoots {
        generation: result.generation,
        projects,
    })
}
