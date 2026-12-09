use std::collections::{BTreeMap, BTreeSet};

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
    let mut ignored = BTreeSet::new();
    let mut statement = conn.prepare(
        "SELECT runner, harness, session,
                CASE WHEN json_valid(context) THEN json_extract(context, '$.project_id') END,
                CASE WHEN json_valid(context) THEN json_extract(context, '$.ignored_project_pins') END
           FROM memory_contexts",
    )?;
    let mut rows = statement.query([])?;
    while !budget.expired() {
        let Some(row) = rows.next()? else { break };
        if let Some(pins) = row
            .get::<_, Option<String>>(4)?
            .and_then(|pins| serde_json::from_str::<Vec<String>>(&pins).ok())
        {
            ignored.extend(pins.into_iter().filter(|pin| package_word(pin)));
        }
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
        // Doctor reads the stored decision, not the serving process's RAM.
        // A catalog chain held by the module need not be held by the CLI.
        if context.as_ref().is_some_and(|context| {
            context.profile.state == "resolved"
                && crate::memory_profile::project::origin(context) == Some("catalog")
        }) {
            if pack
                .publisher
                .and_then(|publisher| publisher["first_party"].as_bool())
                != Some(true)
            {
                let name = pack
                    .name
                    .filter(|name| package_word(name))
                    .unwrap_or("(unknown pack)");
                let version = pack
                    .version
                    .filter(|version| package_word(version))
                    .unwrap_or("(unknown version)");
                let publisher = pack
                    .publisher
                    .and_then(|publisher| publisher["scope"].as_str())
                    .filter(|scope| package_word(scope))
                    .unwrap_or("(unknown publisher)");
                findings.push(finding(
                    &project_finding_id("memory.pack_third_party.", &project),
                    Severity::Info,
                    &format!(
                        "This project uses {name} {version} from {publisher}, not from CortexKit."
                    ),
                    project_evidence(project).into_iter().collect(),
                ));
            }
            continue;
        }
        if let Some(reason) = pack.reason {
            let mut details = vec![code("pack_state", pack.state)];
            let id = project_finding_id("memory.pack_refused.", &project);
            details.extend(project_evidence(project));
            findings.push(finding(
                &id,
                Severity::Warning,
                &format!("{}: {reason}; memories are not saved and nightly tasks do not run for this project. See session state in the apps or the module startup log.", pack.state),
                details,
            ));
        }
    }
    for pin in ignored.into_iter().take_while(|_| !budget.expired()) {
        findings.push(finding(
            &project_finding_id("memory.pack_ignored_pin.", &pin),
            Severity::Info,
            &format!("Ignored the agent's project memory pack pin {pin}; the project's record decides the pack."),
            Vec::new(),
        ));
    }
    Ok(())
}

fn project_evidence(project: String) -> Option<Evidence> {
    Evidence::new("project", EvidenceValue::Ref(project)).ok()
}

fn package_word(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= 105
        && word.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'@' | b'/' | b'-' | b'_' | b'.' | b'+')
        })
}

fn project_finding_id(prefix: &str, project: &str) -> String {
    let id = format!("{prefix}{project}");
    if FindingId::new(&id).is_ok() {
        id
    } else {
        let digest = format!("{:x}", Sha256::digest(project.as_bytes()));
        format!("{prefix}{}", &digest[..16])
    }
}
