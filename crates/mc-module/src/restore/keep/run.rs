use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;

use cortexkit_restore::folder::{FolderError, Handoff};
use cortexkit_restore::run::{Phase, RestoreRunReply};
use cortexkit_restore::What;
use serde_json::Value;

/// What the service said about a run: the run, or why it refuses to tell.
pub type Answer = Result<Value, String>;

/// What the confirmed plan says to this start: the Fonsos of this computer
/// that the person gives up, or that the backup comes from another computer
/// than the one that the person confirmed. Nothing may be opened then.
pub type Confirmed = Result<BTreeSet<String>, FolderError>;

/// Ask after module registration with CortexKit, when an outbound connection
/// can be opened. An error of `request` means that nobody answered, and only
/// then it asks again. Without a verified plan, keep all Fonsos.
pub async fn ask<E: std::fmt::Display, F: Future<Output = Result<Answer, E>>>(
    handoff: &Handoff,
    module: &str,
    mut request: impl FnMut(String, Duration) -> F,
) -> Confirmed {
    let Some(run) = handoff.restore_run.as_deref() else {
        return Ok(BTreeSet::new());
    };
    use tokio::time::{sleep_until, timeout, Instant};
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last_error = None;
    loop {
        let start = Instant::now();
        if start >= deadline {
            break;
        }
        let limit = Duration::from_secs(10).min(deadline - start);
        match timeout(limit, request(run.to_owned(), limit)).await {
            Ok(Ok(Ok(reply))) => return confirmed(reply, handoff, run, module),
            Ok(Ok(Err(refusal))) => {
                // It doesn't know the run, or is too old for restores.
                tracing::warn!(%refusal, "ck-mc: the service refused the restore plan; keeping all local Fonsos");
                return Ok(BTreeSet::new());
            }
            Ok(Err(error)) => last_error = Some(error.to_string()),
            Err(_) => last_error = None,
        }
        // A service that is still starting may refuse the connection immediately.
        sleep_until((start + Duration::from_secs(1)).min(deadline)).await;
    }
    tracing::warn!(
        ?last_error,
        "ck-mc: the restore plan did not answer in sixty seconds; keeping all local Fonsos"
    );
    Ok(BTreeSet::new())
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn retries_without_an_answer_for_sixty_seconds_but_takes_every_answer() {
    use std::{cell::Cell, future};
    use tokio::time::Instant;

    let start = Instant::now();
    let tries = Cell::new(0);
    let handoff = Handoff::new(crate::MODULE_ID, vec![]).with_restore_run("rr_run");
    let lost = ask(&handoff, crate::MODULE_ID, |_, _| {
        tries.set(tries.get() + 1);
        future::pending::<Result<Answer, &'static str>>()
    })
    .await
    .unwrap();
    assert!(lost.is_empty());
    assert_eq!(tries.get(), 6);
    assert!((Duration::from_secs(60)..Duration::from_millis(60_010)).contains(&start.elapsed()));

    let stopped = serde_json::json!({
        "op": "restore.run", "state": "stopped", "run": "rr_run"
    });
    for answer in [Ok(stopped), Err("run_unknown".to_owned())] {
        let start = Instant::now();
        let tries = Cell::new(0);
        let lost = ask(&handoff, crate::MODULE_ID, |_, _| {
            tries.set(tries.get() + 1);
            future::ready(Ok::<_, &'static str>(answer.clone()))
        })
        .await
        .unwrap();
        assert!(lost.is_empty());
        assert_eq!(tries.get(), 1);
        assert!(start.elapsed().is_zero());
    }
}

#[cfg(test)]
#[test]
fn truncated_fonso_row_logs_the_counts_and_keeps_unnamed_fonsos() {
    use cortexkit_restore::plan::{LostHere, Plan, PlanModule};
    use cortexkit_restore::run::restore_document_sha256;

    let mut plan = Plan::default();
    plan.backup.commit_hash = "a".repeat(64);
    plan.modules.push(PlanModule {
        module: "entorhinal".into(),
        lost_here: vec![LostHere::from_all(
            What::FONSOS,
            (0..250).map(|id| format!("fon_{id:03}")).collect(),
            None,
        )
        .unwrap()],
        ..Default::default()
    });
    let digest = restore_document_sha256(&plan.canonical_bytes().unwrap());
    let response = serde_json::json!({
        "op": "restore.run", "state": "running", "run": "rr_fixture", "plan": plan,
        "plan_sha256": digest, "step": {"module": crate::MODULE_ID, "phase": "start"}
    });
    let handoff = Handoff::new(crate::MODULE_ID, vec![]);
    let (lost, log) =
        crate::test_log::logged(|| confirmed(response, &handoff, "rr_fixture", crate::MODULE_ID));
    let lost = lost.unwrap();
    assert_eq!(lost.len(), 200);
    assert!(!lost.contains("fon_240"));
    assert!(
        log.contains("lists more lost Fonsos than it names"),
        "{log}"
    );
    assert!(log.contains("250") && log.contains("named=200"), "{log}");
}

fn confirmed(reply: Value, handoff: &Handoff, run: &str, module: &str) -> Confirmed {
    // The shared restore crate cannot decode a plan with a deletion row
    // without IDs. Check for that case so we can log why all Fonsos stay.
    if reply["plan"]["modules"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|module| module["lost_here"].as_array().into_iter().flatten())
        .any(|row| row["what"] == What::FONSOS && row["ids"].as_array().is_none_or(Vec::is_empty))
    {
        tracing::warn!(
            "ck-mc: the restore plan did not name every lost Fonso; keeping all local Fonsos"
        );
        return Ok(BTreeSet::new());
    }
    let reply = match RestoreRunReply::from_value(reply) {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!(%error, "ck-mc: the restore plan could not be read; keeping all local Fonsos");
            return Ok(BTreeSet::new());
        }
    };
    // This also checks that the answer is about our run, and that it is running.
    let (plan, step) = match reply.verify_step_for(run, module) {
        Ok(verified) => verified,
        Err(error) => {
            tracing::warn!(%error, "ck-mc: the restore plan could not be read; keeping all local Fonsos");
            return Ok(BTreeSet::new());
        }
    };
    // CortexKit puts a copied folder into place by itself. This start is the
    // first moment at which the module has both the folder and the plan.
    handoff.check_source(plan)?;
    if step.phase != Phase::Start {
        tracing::warn!(phase = ?step.phase, "ck-mc: the restore plan is not at module start; keeping all local Fonsos");
        return Ok(BTreeSet::new());
    }
    Ok(plan
        .modules
        .iter()
        .flat_map(|module| &module.lost_here)
        .filter(|row| row.what.as_str() == What::FONSOS)
        .inspect(|row| {
            if row.count.is_some_and(|count| count > row.ids.len() as u64) {
                tracing::warn!(count = ?row.count, named = row.ids.len(), "ck-mc: the restore plan lists more lost Fonsos than it names; keeping the unnamed Fonsos");
            }
        })
        .flat_map(|row| row.ids.iter().cloned())
        .collect())
}
