//! Preview the kept review, then require a fresh registry check after the yes.

use cortexkit_role_user_commands::Preview;
use serde_json::{json, Map, Value};
use subc_protocol::ErrorBody;

use super::owner::{self, count, Deletion, Plan};
use super::{invalid, Noun, RunReply, Subject};
use crate::app_read::project_removal::{leftovers, receipt, Scope};
use crate::context_db::ContextDb;

pub(crate) const ID: &str = "project_leftovers_delete";

pub(crate) struct Access<'a, C> {
    pub(crate) module: &'a crate::module::Module<C>,
    pub(crate) computer: Option<String>,
    pub(crate) project_exists: Option<bool>,
}

#[derive(PartialEq, Eq)]
pub(super) struct Target {
    pub(super) project: String,
    pub(super) digest: String,
    pub(super) groups: Vec<String>,
    pub(super) summary: String,
    pub(super) count: usize,
}

fn noun(kind: &str, count: usize) -> &'static str {
    let pairs = match kind {
        "memories" => return Noun::Memory.for_count(count as u64),
        "notes" | "notes_in_chats" => return Noun::Note.for_count(count as u64),
        "observations" => return Noun::Observation.for_count(count as u64),
        "answers" => ("stored answer", "stored answers"),
        "chats" => ("chat", "chats"),
        "summaries" => ("summary", "summaries"),
        "task_runs" => ("nightly task run", "nightly task runs"),
        "keeper_rows" => ("keeper entry", "keeper entries"),
        "docs_proposals" => ("docs proposal", "docs proposals"),
        "indexed_commits" => ("indexed commit", "indexed commits"),
        "answer_candidates" => ("answer candidate", "answer candidates"),
        _ => ("item", "items"),
    };
    if count == 1 {
        pairs.0
    } else {
        pairs.1
    }
}

fn label(group: &str) -> &'static str {
    match group {
        "memories_local" => "Local memories",
        "memories_shared" => "Shared memories",
        "answers_local" => "Local stored answers",
        "answers_shared" => "Shared stored answers",
        "chats" => "Chat summaries and search entries",
        "notes" => "Project notes",
        "records" => "Nightly-task records and commit index",
        _ => "Reviewed items",
    }
}

fn quantities(counts: &[(&str, usize)]) -> String {
    let parts = counts
        .iter()
        .map(|(kind, n)| format!("{n} {}", noun(kind, *n)))
        .collect::<Vec<_>>();
    match parts.split_last() {
        Some((last, before)) if !before.is_empty() => {
            format!("{} and {last}", before.join(", "))
        }
        _ => parts.concat(),
    }
}

pub(super) fn plan<'a>(
    db: &'a ContextDb,
    computer: Option<&str>,
    project_exists: Option<bool>,
    subject: &Subject,
    args: &Map<String, Value>,
    stamp: &dyn Fn(Value) -> String,
) -> Result<Plan<'a>, ErrorBody> {
    let Subject::Project { project_id } = subject else {
        return Err(invalid("subject"));
    };
    if project_id.strip_prefix("pj-").is_none_or(str::is_empty)
        || !project_id.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(invalid("subject"));
    }
    let digest = args["review_digest"]
        .as_str()
        .filter(|digest| receipt::hex(digest, 64))
        .ok_or_else(|| invalid("review_digest"))?;
    let mut groups = Vec::new();
    for group in args["groups"]
        .as_str()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
    {
        if !leftovers::GROUPS.contains(&group) || groups.iter().any(|other| other == group) {
            return Err(invalid("groups"));
        }
        groups.push(group.to_owned());
    }
    let version = stamp(json!(computer));
    let unavailable = |reason| Ok(Plan::unavailable(version.clone(), reason));
    match project_exists {
        Some(true) => return unavailable("project_exists"),
        None => return unavailable("unavailable"),
        Some(false) => {}
    }
    let Some(computer) = computer else {
        return unavailable("unavailable");
    };
    let review = match leftovers::review(
        db,
        computer,
        project_id,
        digest,
        &groups,
        crate::memory_writes::now_ms(),
    ) {
        Ok(Ok(review)) => review,
        Ok(Err(reason)) => return unavailable(reason),
        Err(_) => return unavailable("store_unavailable"),
    };
    let scope = |scope| {
        review
            .groups
            .iter()
            .filter(|g| g.scope == scope)
            .flat_map(|g| g.counts.iter().copied())
            .filter(|(_, n)| *n != 0)
            .collect::<Vec<_>>()
    };
    let local = scope(Scope::ThisComputer);
    let shared = scope(Scope::AllComputers);
    let (local_list, shared_list) = (quantities(&local), quantities(&shared));
    let total = |counts: &[(&str, usize)]| counts.iter().map(|(_, n)| *n).sum::<usize>();
    let (here, everywhere) = (total(&local), total(&shared));
    let mut preview = Preview::new(version, true);
    let effect = match (here, everywhere) {
        (0, 0) => "Nothing in the selected groups will be deleted from any computer.".to_owned(),
        (_, 0) => format!("Deletes {local_list} for good on this computer only, not on other computers."),
        (0, _) => format!("Deletes {shared_list} for good on all your computers. No local-only data is deleted."),
        _ => format!("Deletes {local_list} on this computer only and {shared_list} on all your computers, for good."),
    };
    // The wire caps the effect at 120 characters; the facts still carry
    // the per-kind counts if only the two scope totals fit in the sentence.
    preview.effect = Some(if effect.len() <= 120 {
        effect
    } else {
        format!("Permanently deletes {here} items here only and {everywhere} across all your computers.")
    });
    preview.facts = Some(
        review
            .groups
            .iter()
            .flat_map(|group| {
                group.counts.iter().map(move |(kind, n)| {
                    let unit = match *kind {
                        "memories" => Some(Noun::Memory),
                        "notes" | "notes_in_chats" => Some(Noun::Note),
                        "observations" => Some(Noun::Observation),
                        _ => None,
                    };
                    let field = if group.counts.len() == 1 {
                        label(&group.group).to_owned()
                    } else {
                        format!("{}: {}", label(&group.group), noun(kind, 2))
                    };
                    count(&field, *n, unit)
                })
            })
            .collect(),
    );
    // Keep the approval sentence compact when every kind of stored data is selected.
    let scope = match (here, everywhere) {
        (0, 0) => "(0 reviewed items)".to_owned(),
        (_, 0) => format!("on this computer only ({local_list})"),
        (0, _) => format!("on all your computers ({shared_list})"),
        _ => format!("({local_list} on this computer only; {shared_list} on all your computers)"),
    };
    let summary = format!("Delete what the removed project left {scope} for good");
    let count = here + everywhere;
    let summary = if summary.len() <= 256 {
        summary
    } else {
        format!("Delete what the removed project left for good ({here} items on this computer only; {everywhere} items on all your computers)")
    };
    Ok(Plan::permanent(
        preview,
        Deletion::Leftovers(Target {
            project: project_id.clone(),
            digest: digest.to_owned(),
            groups,
            count,
            summary,
        }),
    ))
}

pub(super) fn answer(db: &ContextDb, job: &leftovers::Job) -> Result<RunReply, ErrorBody> {
    let progress = leftovers::progress_for(db, job).map_err(|_| owner::unavailable_error())?;
    let mut reply = RunReply::new(match job.state() {
        leftovers::State::Finished => "applied",
        leftovers::State::Running => "started",
        leftovers::State::ProjectExists => "project_exists",
    });
    let mut facts = Vec::new();
    for group in progress {
        // The progress counter combines memories and observations in their group.
        let label = match group.group.as_str() {
            "memories_local" => "Local memories and observations",
            "memories_shared" => "Shared memories and observations",
            _ => label(&group.group),
        };
        facts.push(count(
            &format!("{label} deleted"),
            group.deleted as usize,
            None,
        ));
        if group.kept_changed != 0 {
            facts.push(count(
                &format!("{label} kept because they changed"),
                group.kept_changed as usize,
                None,
            ));
        }
    }
    reply.facts = Some(facts);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_read::project_removal::review;
    use crate::replica::hub::InMemoryHub;
    use crate::replica::sharing::State;
    use crate::replica::test_support::{box_of, memory, Computer};
    use crate::user_commands::delete_approval::{ask, Approval, Check, Command, Targets};

    #[test]
    fn counts_read_as_a_list_in_a_sentence() {
        let all = [("memories", 7), ("observations", 1), ("notes", 2)];
        for (kinds, text) in [
            (0, ""),
            (1, "7 memories"),
            (2, "7 memories and 1 observation"),
            (3, "7 memories, 1 observation and 2 notes"),
        ] {
            assert_eq!(quantities(&all[..kinds]), text);
        }
    }

    #[tokio::test]
    async fn approved_shared_rows_use_ordinary_tombstones_and_keep_local_changes() {
        let hub = InMemoryHub::new();
        // The deleting computer is not the fleet's lowest ID.
        let (a, b) = (Computer::new(&hub, 2), Computer::new(&hub, 1));
        let project = "pj-leftovers";
        let changed = memory(&a, project, "Will be changed");
        memory(&a, project, "Reviewed original");
        a.execute("INSERT INTO primers(project_path,question,answer,created_at,updated_at,last_observed_at)
                   VALUES ('pj-leftovers','Question?','Reviewed answer',1,1,1)");
        a.sync().await;
        b.sync().await;
        assert_eq!(b.value::<i64>("SELECT count(*) FROM memories"), 2);
        assert_eq!(b.value::<i64>("SELECT count(*) FROM primers"), 1);
        let computer = box_of(2);
        let now = crate::memory_writes::now_ms();
        let review = review(&a.db, None, project, &computer, State::On, now).unwrap();
        let target = Target {
            project: project.into(),
            digest: review["review_digest"].as_str().unwrap().into(),
            groups: vec!["memories_shared".into(), "answers_shared".into()],
            summary: "Delete 2 memories and 1 stored answer for good".into(),
            count: 3,
        };
        let request_id = "shared-owner-delete";
        let Approval::Leftovers(approval) = ask(
            Check::Fake(&|_, _| Box::pin(async { Ok(()) })),
            Command::ProjectLeftovers,
            request_id,
            Targets::Leftovers(&target),
        )
        .await
        .unwrap() else {
            panic!("wrong approval kind");
        };
        let request = |groups| leftovers::Request {
            computer: &computer,
            id: request_id,
            project,
            digest: &target.digest,
            groups,
            fingerprint: "fingerprint",
        };
        assert!(matches!(
            leftovers::approve(&a.db, request(&target.groups[..1]), &approval, now),
            Ok(Err("preview_stale"))
        ));
        assert!(leftovers::load(&a.db, &computer, request_id)
            .unwrap()
            .is_none());
        let job = leftovers::approve(&a.db, request(&target.groups), &approval, now)
            .unwrap()
            .unwrap();
        a.execute(&format!(
            "UPDATE memories SET content = 'Changed locally' WHERE id = {changed}"
        ));
        // Peer changes after review intentionally do not defend against an ordinary tombstone.
        b.execute(
            "UPDATE memories SET content = 'Changed on peer' WHERE content = 'Reviewed original'",
        );
        assert!(job.apply(&a.db).unwrap().is_empty());
        assert_eq!(a.texts("SELECT content FROM memories"), ["Changed locally"]);
        assert_eq!(
            a.value::<i64>("SELECT count(*) FROM project_removal_tombstones"),
            0
        );
        assert_eq!(
            a.value::<i64>("SELECT count(*) FROM replica_outbox WHERE change = 'delete'"),
            2
        );
        assert_eq!(a.value::<i64>("SELECT count(*) FROM project_removal_groups WHERE deleted = 1 AND kept_changed = 1"), 1);
        assert_eq!(
            a.value::<i64>("SELECT count(*) FROM memory_journal WHERE operation = 'person_delete'"),
            1
        );
        a.sync().await;
        b.sync().await;
        assert_eq!(b.texts("SELECT content FROM memories"), ["Changed locally"]);
        assert_eq!(b.value::<i64>("SELECT count(*) FROM primers"), 0);
    }
}
