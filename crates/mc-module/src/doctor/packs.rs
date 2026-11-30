use std::collections::BTreeMap;

use cortexkit_doctor::{Evidence, EvidenceValue, Finding, FindingId, Severity};
use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::store::Store;

use super::{code, finding, Budget};

pub(super) fn read(
    conn: &Connection,
    budget: &Budget,
    findings: &mut Vec<Finding>,
) -> rusqlite::Result<()> {
    let mut groups = BTreeMap::<String, Vec<SessionRef>>::new();
    let mut statement = conn.prepare(
        "SELECT runner, harness, session,
                CASE WHEN json_valid(context) THEN json_extract(context, '$.project_id') END
           FROM memory_contexts",
    )?;
    let mut rows = statement.query([])?;
    while !budget.expired() {
        let Some(row) = rows.next()? else { break };
        if let Some(project) = row.get::<_, Option<String>>(3)?.filter(|id| !id.is_empty()) {
            groups.entry(project).or_default().push(SessionRef::new(
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ));
        }
    }
    for (project, sessions) in groups {
        let keys = sessions.iter().take_while(|_| !budget.expired());
        let key = Store::latest_memory_context_in(conn, keys);
        if budget.expired() {
            break;
        }
        let context = key.and_then(|key| Store::memory_context_in(conn, &key));
        let pack = crate::memory_categories::pack_state(context.as_ref());
        if let Some(reason) = pack.reason {
            let mut details = vec![code("pack_state", pack.state)];
            let id = project_finding_id(&project);
            if let Ok(project) = Evidence::new("project", EvidenceValue::Ref(project)) {
                details.push(project);
            }
            findings.push(finding(
                &id,
                Severity::Warning,
                &format!("{}: {reason}; memories are not saved and nightly tasks do not run for this project. See session state in the apps or the module startup log.", pack.state),
                details,
            ));
        }
    }
    Ok(())
}

fn project_finding_id(project: &str) -> String {
    const PREFIX: &str = "memory.pack_refused.";
    let id = format!("{PREFIX}{project}");
    if FindingId::new(&id).is_ok() {
        id
    } else {
        let digest = format!("{:x}", Sha256::digest(project.as_bytes()));
        format!("{PREFIX}{}", &digest[..16])
    }
}
