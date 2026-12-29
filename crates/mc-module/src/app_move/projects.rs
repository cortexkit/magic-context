//! Resolve the move's project targets and reuse the project's import batches.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, TransactionBehavior};
use serde_json::json;

use crate::import::copies::PreparedCopy;
use crate::import::origins::MoveOwner;

use super::engine::{blocking, Backend};
use super::state::{self, encode, now};
use super::units::{self, Creation, Ensure, Unit};

async fn save(
    path: &Path,
    id: &str,
    unit: Unit,
    receipt: Option<(String, Creation)>,
) -> Result<Unit, Refusal> {
    let path = path.to_owned();
    let id = id.to_owned();
    blocking(move || {
        let mut conn = state::write(&path)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        units::put(&tx, &id, &unit)?;
        if let Some((project, created)) = receipt {
            let mut record = state::load(&tx, &id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            match created {
                Creation::Created => {
                    record.totals.creation_unknown.remove(&project);
                    record.totals.created.insert(project);
                }
                Creation::Unknown if !record.totals.created.contains(&project) => {
                    record.totals.creation_unknown.insert(project);
                }
                Creation::Unknown | Creation::Existing => (),
            }
            tx.execute(
                "UPDATE app_moves SET totals=?2,updated_at_ms=?3 WHERE move_id=?1",
                params![id, encode(&record.totals)?, now()],
            )?;
        }
        tx.commit()?;
        Ok(unit)
    })
    .await
}

pub(super) async fn copy(
    path: &Path,
    id: &str,
    mut unit: Unit,
    snapshot: Arc<PreparedCopy>,
    service: &dyn Backend,
) -> Result<(), Refusal> {
    let started = std::time::Instant::now();
    let key = unit.key.clone();
    let result = async {
        if unit.state == "copying" {
            let path = path.to_owned();
            let id = id.to_owned();
            let key = key.clone();
            blocking(move || super::cleanup::remove_scope(&path, &id, Some(&key), false)).await?;
        }
        unit.state = "copying".into();
        let mut unit = save(path, id, unit, None).await?;
        let mut targets = BTreeSet::new();
        let mut excluded = false;
        for folder in unit.info.folders.clone() {
            match unit.targets.get(&folder) {
                Some(Ensure::Project { project, .. }) => {
                    targets.insert(project.clone());
                    continue;
                }
                Some(Ensure::Refused(reason)) => {
                    excluded |= reason == "no_project";
                    continue;
                }
                _ => (),
            }
            let interrupted = matches!(
                unit.targets.insert(folder.clone(), Ensure::Started),
                Some(Ensure::Started)
            );
            unit = save(path, id, unit, None).await?;
            let (answer, receipt) = match service.ensure(&folder).await {
                Ok(answer)
                    if !answer.project_id.is_empty()
                        && !answer.path.is_empty()
                        && (!answer.created || answer.unmanaged) =>
                {
                    let created = if answer.created {
                        Creation::Created
                    } else if interrupted && answer.unmanaged {
                        Creation::Unknown
                    } else {
                        Creation::Existing
                    };
                    let project = answer.project_id;
                    targets.insert(project.clone());
                    (
                        Ensure::Project {
                            project: project.clone(),
                            created,
                        },
                        Some((project, created)),
                    )
                }
                Ok(_) => {
                    return Err(Refusal::new(
                        "project_unavailable",
                        "The project service did not name a usable project.",
                        None,
                    ))
                }
                Err(error) if error.code == "unmanaged_folder_excluded" => {
                    excluded = true;
                    (Ensure::Refused("no_project".into()), None)
                }
                Err(error)
                    if matches!(error.code.as_str(), "root_not_found" | "not_a_directory") =>
                {
                    (Ensure::Refused("folder_not_found".into()), None)
                }
                Err(error) => return Err(error),
            };
            unit.targets.insert(folder, answer);
            unit = save(path, id, unit, receipt).await?;
        }
        if key.kind == "person" {
            targets.insert(String::new());
        }
        let count = targets.len();
        if count == 0 {
            unit.state = "left".into();
            unit.reason = Some(
                if excluded {
                    "no_project"
                } else {
                    "folder_not_found"
                }
                .into(),
            );
        } else {
            let path = path.to_owned();
            let id = id.to_owned();
            let key = key.clone();
            blocking(move || {
                let mut conn = state::write(&path)?;
                for target in targets {
                    crate::import::project::copy_move_unit(
                        &mut conn,
                        &snapshot,
                        &target,
                        MoveOwner {
                            id: &id,
                            kind: key.kind,
                            source: &key.source,
                        },
                    )?;
                }
                Ok(())
            })
            .await?;
            unit.state = "done".into();
        }
        save(path, id, unit, None).await?;
        Ok(count)
    }
    .await;
    match result {
        Ok(count) => {
            tracing::info!(
                move_id = id,
                kind = key.kind,
                targets = count,
                elapsed_ms = started.elapsed().as_millis(),
                "ck-mc: moved project knowledge"
            );
            Ok(())
        }
        Err(mut error) => {
            error.detail = Some(if key.kind == "project" {
                json!({"project": key.source})
            } else {
                json!({"person": true})
            });
            Err(error)
        }
    }
}
