//! Revision-bound removal messages. The normal replica delete remains unconditional.

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::seal::SealInput;
use super::{schema, snapshot, wire};
use super::{Admission, Replica, RoundError, BATCH};

pub(super) const KIND: &str = "project_removal_tombstone";

#[cfg(test)]
#[path = "removal_tests.rs"]
mod tests;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Tombstone {
    kind: String,
    pub(super) row_kind: String,
    pub(super) global_id: String,
    revision: i64,
    base_revision: i64,
    change: String,
    writer: wire::Writer,
    pub(super) digest: String,
    pub(super) removal_id: String,
    pub(super) shared_with: Vec<String>,
}

fn is_hex(value: &str, len: usize) -> bool {
    crate::app_read::project_removal::receipt::hex(value, len)
}

impl Tombstone {
    pub(super) fn decode(
        bytes: &[u8],
        envelope: &wire::Envelope,
        subject: &str,
    ) -> Result<Self, String> {
        let body: Self = serde_json::from_slice(bytes)
            .map_err(|_| "invalid project removal tombstone".to_owned())?;
        let subject_kind = subject.split('.').nth(3).unwrap_or_default();
        let kind_matches = matches!(
            (body.row_kind.as_str(), subject_kind),
            ("memory", "project") | ("observation", "observation") | ("primer", "primer")
        );
        if body.kind != KIND
            || body.global_id != envelope.global_id
            || body.revision != envelope.revision
            || !kind_matches
            || !is_hex(&body.removal_id, 32)
            || !is_hex(&body.digest, 64)
            || body.shared_with.len() > 32
            || body.shared_with.first() != Some(&body.writer.box_id)
            || !body.shared_with.iter().all(|id| is_hex(id, 32))
            || !body.shared_with.windows(2).all(|ids| ids[0] < ids[1])
        {
            return Err("inconsistent project removal tombstone".into());
        }
        Ok(body)
    }
}

pub(crate) fn table_for_store(table: &str) -> Option<&'static schema::Table> {
    schema::TABLES
        .into_iter()
        .find(|candidate| candidate.name == table)
}

pub(crate) fn bookkeeping(kind: &str, column: &str) -> bool {
    match kind {
        // Keeper finalize/proposals and verify stamp verified_at; classify
        // and turn two stamp classified_at; compress_cues writes the cue,
        // its hash/time, and its rejection count. None changes the memory.
        "memory" => {
            matches!(column, "verified_at" | "classified_at") || column.starts_with("mural_cue")
        }
        // refresh_primers::promote records candidate support and when it was
        // seen; refresh_primers records when it wrote the answer.
        "primer" => matches!(
            column,
            "total_support" | "last_observed_at" | "answer_refreshed_at"
        ),
        // The automatic reviewer and the person's promote and dismiss actions
        // stamp consumption. The observation remains selected; a promoted
        // memory is a separate row and does not go with it.
        "observation" => column == "consumed_at",
        _ => false,
    }
}

/// A retry updates when and at which revision the dreamer last attempted a
/// mapping or verification, not the evidence it found. Keep the verification
/// time, commit, spans and other evidence in the reviewed content.
pub(crate) fn strip_metadata_bookkeeping(metadata: &mut Value) {
    if let Value::Object(object) = metadata {
        for key in [
            "dreamerMappingAttempt",
            "dreamerCheckedAt",
            crate::dreamer::tasks::verify::CHECKED_REVISION_KEY,
            crate::dreamer::tasks::verify::NOT_CODE_KEY,
        ] {
            object.remove(key);
        }
        if object.is_empty() {
            *metadata = Value::Null;
        }
    }
}

/// Hash the replicated content, not a local revision number. A receiver can
/// add local metadata keys to null, which strips back to an empty object.
/// Those representations have the same shared keys. Link arrays use global
/// identities; applying them sorts the local ids, so their order can differ.
pub(super) fn digest(kind: &str, mut snapshot: Map<String, Value>) -> String {
    snapshot.retain(|column, _| !bookkeeping(kind, column));
    if let Some(metadata) = snapshot.get_mut("metadata_json") {
        strip_metadata_bookkeeping(metadata);
    }
    for field in ["merged_from", "supersedes", "conflicts"] {
        if let Some(Value::Array(links)) = snapshot.get_mut(field) {
            links.sort_by_cached_key(|link| {
                serde_jcs::to_vec(link).expect("a replica link is JSON")
            });
        }
    }
    let bytes = serde_jcs::to_vec(&snapshot).expect("a replica snapshot is JSON");
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn content_digest(
    conn: &Connection,
    kind: &str,
    id: i64,
) -> rusqlite::Result<Option<String>> {
    let pending_links = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM replica_pending_links WHERE kind = ?1 AND local_id = ?2)",
        params![kind, id],
        |row| row.get::<_, bool>(0),
    )?;
    if pending_links {
        return Ok(None);
    }
    Ok(snapshot::read_for_removal(conn, kind, id)?.map(|snapshot| digest(kind, snapshot)))
}

pub(crate) fn settled_digest(
    conn: &Connection,
    kind: &str,
    id: i64,
    global: &str,
) -> rusqlite::Result<Option<String>> {
    if !is_settled(conn, kind, id, global)? {
        return Ok(None);
    }
    content_digest(conn, kind, id)
}

pub(super) fn is_settled(
    conn: &Connection,
    kind: &str,
    id: i64,
    global: &str,
) -> rusqlite::Result<bool> {
    use mc_db::shared_store::change_over::{stage, Stage};

    match stage(conn)? {
        Stage::Converting => return Ok(false),
        Stage::Done(_) => {
            // Only the visible, credited body can be reviewed. Legacy
            // publications can stay in the outbox long after conversion.
            let mapped = conn
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM replica_ids
                    WHERE kind = ?1 AND local_id = ?2 AND global_id = ?3 AND deleted_at IS NULL)",
                )?
                .query_row(params![kind, id, global], |row| row.get::<_, bool>(0))?;
            return if mapped {
                mc_db::shared_store::settled_body(conn, global)
            } else {
                Ok(false)
            };
        }
        Stage::Legacy => {}
    }
    // An unclaimed write may not name the global id yet; a frozen or sent
    // write keeps that id until its echo settles, even if the local id moved.
    Ok(conn.query_row(
        "SELECT seq IS NOT NULL AND deleted_at IS NULL AND NOT EXISTS (
             SELECT 1 FROM replica_outbox o WHERE o.kind = ?1 AND o.local_id = ?2 AND o.state <> 'raised'
         ) AND NOT EXISTS (
             SELECT 1 FROM replica_outbox o WHERE o.global_id = ?3 AND o.state <> 'raised'
          ) FROM replica_ids WHERE global_id = ?3 AND kind = ?1 AND local_id = ?2",
        params![kind, id, global],
        |row| row.get::<_, bool>(0),
    ).optional()?.unwrap_or(false))
}

pub(crate) struct Reviewed<'a> {
    pub(crate) removal: &'a str,
    pub(crate) project: &'a str,
    pub(crate) computer: &'a str,
    pub(crate) shared_with: &'a [String],
    pub(crate) table: &'a str,
    pub(crate) global: &'a str,
    pub(crate) digest: &'a str,
}

/// Delete the matching local row and queue its removal tombstone in the
/// same transaction. None means the row has already gone; false means kept.
pub(crate) fn delete_reviewed(
    tx: &Transaction<'_>,
    reviewed: Reviewed<'_>,
) -> rusqlite::Result<Option<bool>> {
    let table = table_for_store(reviewed.table).ok_or(rusqlite::Error::InvalidQuery)?;
    let selection = match table.kind {
        "memory" => "level = 'project' AND owner_id = ?2",
        "observation" => "project_id = ?2",
        _ => "project_path = ?2",
    };
    let local = tx
        .query_row(
            &format!(
                "SELECT id FROM {} WHERE global_id = ?1 AND ({selection})",
                table.name
            ),
            params![reviewed.global, reviewed.project],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    let Some(local) = local else {
        return Ok(None);
    };
    if settled_digest(tx, table.kind, local, reviewed.global)?.as_deref() != Some(reviewed.digest) {
        return Ok(Some(false));
    }
    let purge = || -> rusqlite::Result<()> {
        tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", [])?;
        super::apply::purge_for_removal(tx, table, local, reviewed.global)?;
        tx.execute("DELETE FROM replica_applying", [])?;
        Ok(())
    };
    use mc_db::shared_store::{
        change_over::{stage, Stage},
        erase_reviewed, overwriting,
    };
    if matches!(stage(tx)?, Stage::Done(_)) {
        tx.execute(
            "INSERT INTO project_removal_tombstones
            (removal_id, computer, global_id, row_kind, digest, project_id, subject, state)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', 'pending')",
            params![
                reviewed.removal,
                reviewed.computer,
                reviewed.global,
                table.kind,
                reviewed.digest,
                reviewed.project
            ],
        )?;
        overwriting(tx, || {
            if table.kind == "memory" {
                mc_db::shared_store::hide_target(tx, local, reviewed.global)?;
            }
            purge()?;
            erase_reviewed(tx, reviewed.global, reviewed.removal, reviewed.shared_with)
        })?;
        return Ok(Some(true));
    }
    let subject = wire::subject(
        table.kind,
        (table.kind == "memory").then_some("project"),
        reviewed.project,
    )
    .map_err(rusqlite::Error::InvalidParameterName)?;
    let body = Tombstone {
        kind: KIND.into(),
        row_kind: table.kind.into(),
        global_id: reviewed.global.into(),
        revision: 1,
        base_revision: 0,
        change: "delete".into(),
        writer: wire::Writer {
            box_id: reviewed.computer.into(),
            store_id: super::store_id(tx)?,
            actor: "project_removal".into(),
            dreamer_epoch: None,
        },
        digest: reviewed.digest.to_owned(),
        removal_id: reviewed.removal.to_owned(),
        shared_with: reviewed.shared_with.to_vec(),
    };
    tx.execute(
        "INSERT INTO project_removal_tombstones (removal_id,computer,global_id,row_kind,digest,project_id,subject,payload,state)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'pending')",
        params![body.removal_id, reviewed.computer, body.global_id, body.row_kind, body.digest, reviewed.project, subject,
            serde_json::to_string(&body).expect("a removal tombstone serializes")],
    )?;
    purge()?;
    Ok(Some(true))
}

impl Replica {
    fn abandon_old_removals(
        &self,
        projects: &super::join_outbox::OldProjects,
    ) -> Result<(), RoundError> {
        let Some(old) = projects.json() else {
            return Ok(());
        };
        let mut abandoned = 0;
        loop {
            let count = self.db.with_connection(|conn| conn.execute(
                "UPDATE project_removal_tombstones SET state = 'abandoned', payload = NULL WHERE rowid IN (
                     SELECT rowid FROM project_removal_tombstones
                     WHERE state = 'pending' AND computer = ?1
                       AND project_id IN (SELECT value FROM json_each(?2)) LIMIT ?3)",
                params![self.box_id, old, BATCH as i64],
            )).map_err(|error| error.to_string())?;
            abandoned += count;
            if count < BATCH {
                break;
            }
        }
        if abandoned > 0 {
            tracing::warn!(
                abandoned,
                "ck-mc: project removal tombstones could not be sent after a fleet join"
            );
        }
        Ok(())
    }

    pub(super) async fn publish_removals(
        &self,
        admission: &Admission<'_>,
    ) -> Result<usize, RoundError> {
        let has_pending = self.db.with_connection(|conn| conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_removal_tombstones WHERE state = 'pending' AND computer = ?1)",
            [&self.box_id], |row| row.get::<_, bool>(0),
        )).map_err(|error| error.to_string())?;
        if !has_pending {
            return Ok(0);
        }
        admission.boundary().await?;
        let listed = admission.old_projects();
        let old = self
            .db
            .with_connection(|conn| listed.with_recorded(conn))
            .map_err(|error| error.to_string())?;
        self.abandon_old_removals(&old)?;
        let pending = self.db.with_connection(|conn| {
            conn.prepare(
                "SELECT payload, subject FROM project_removal_tombstones WHERE state = 'pending' AND computer = ?1
                   AND NOT EXISTS (SELECT 1 FROM json_each(?3) WHERE value = project_id)
                  ORDER BY removal_id, global_id LIMIT ?2",
            )?.query_map(params![self.box_id, BATCH as i64, old.json()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()
        }).map_err(|error| error.to_string())?;
        if pending.is_empty() {
            return Ok(0);
        }
        let mut batch = Vec::new();
        for (payload, subject) in pending {
            let body =
                serde_json::from_str::<Tombstone>(&payload).map_err(|error| error.to_string())?;
            batch.push((body, subject));
        }
        let inputs: Vec<_> = batch
            .iter()
            .map(|(body, subject)| SealInput {
                aad: wire::aad(&body.global_id, body.revision, subject),
                plaintext: zeroize::Zeroizing::new(
                    serde_jcs::to_vec(body).expect("a removal tombstone serializes"),
                ),
            })
            .collect();
        admission.checkpoint().await?;
        let sealed = self
            .sealer
            .seal_batch(&inputs)
            .await
            .map_err(|error| error.to_string())?;
        if sealed.len() != batch.len() {
            return Err("the vault did not seal the removal tombstone batch"
                .to_owned()
                .into());
        }
        let mut sent = 0;
        for ((body, subject), sealed) in batch.into_iter().zip(sealed) {
            admission.checkpoint().await?;
            let listed = admission.old_projects();
            // A join can commit during sealing or an earlier send before the
            // Entorhinal change marker reaches the gate. Re-read recorded joins
            // for every publish, as the ordinary outbox does.
            let Some((project, old)) = self.db.with_connection(|conn| -> rusqlite::Result<_> {
                let project = conn.prepare_cached(
                    "SELECT project_id FROM project_removal_tombstones
                      WHERE removal_id = ?1 AND global_id = ?2 AND computer = ?3 AND state = 'pending'",
                )?.query_row(params![body.removal_id, body.global_id, self.box_id], |row| row.get::<_, String>(0)).optional()?;
                project.map(|project| Ok((project, listed.with_recorded(conn)?))).transpose()
            }).map_err(|error| error.to_string())? else {
                continue;
            };
            if old.contains(&project) {
                self.abandon_old_removals(&old)?;
                continue;
            }
            let id = format!("{KIND}/{}/{}", body.removal_id, body.global_id);
            let bytes = wire::Envelope {
                global_id: body.global_id.clone(),
                revision: body.revision,
                epoch: sealed.epoch,
                nonce: sealed.nonce,
                ciphertext: sealed.ciphertext,
            }
            .to_bytes();
            if bytes.len() > wire::MAX_ENVELOPE_BYTES {
                return Err("the removal tombstone exceeded the hub envelope limit"
                    .to_owned()
                    .into());
            }
            self.hub
                .publish(&subject, &id, bytes)
                .await
                .map_err(|error| error.to_string())?;
            self.db
                .with_connection(|conn| {
                    conn.execute(
                        "UPDATE project_removal_tombstones SET state = 'sent', payload = NULL
                     WHERE removal_id = ?1 AND global_id = ?2 AND computer = ?3 AND state = 'pending'",
                        params![body.removal_id, body.global_id, self.box_id],
                    )
                })
                .map_err(|error| error.to_string())?;
            sent += 1;
        }
        Ok(sent)
    }
}
