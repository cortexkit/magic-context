//! Prefrontal calls this after its runner releases the quick chat. The
//! retire hold covers the bare id because some archive tables omit harness.

use super::*;
use crate::agent_data::gate::{Gate, Retired};
use crate::agent_data::journal::Imports;
use crate::catalog::Preset;
use crate::preset::HistorySource;
use crate::retire::{self, Host};
use cortexkit_role_compaction::wire::Refusal;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(crate) const METHOD: &str = "chat.erase";
const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    harness: String,
    session: String,
}

fn chat_live() -> Refusal {
    Refusal::new(
        "chat_live",
        "Magic Context has not finished draining this chat.",
        Some(json!({"retryable": true})),
    )
}

fn not_a_session() -> Refusal {
    Refusal::new(
        "not_a_session",
        "This chat is not an unambiguous Magic Context session chat.",
        None,
    )
}

fn unavailable(error: impl std::fmt::Display) -> Refusal {
    Refusal::new(
        "store_unavailable",
        format!("Magic Context could not erase the chat: {error}"),
        None,
    )
}

fn conflict(request: &Request, holder: impl std::fmt::Debug) -> Refusal {
    tracing::warn!(session = %request.session, harness = %request.harness, ?holder,
        "ck-mc: chat.erase refused a conflicting holder of the chat id");
    not_a_session()
}

struct Hold {
    gate: Arc<Gate>,
    session: String,
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.gate.release_erasing(&self.session);
    }
}

/// Taking the erase hold either holds the chat id with the live evidence
/// the erase then scans, or finds the chat already gone: a retire that
/// deleted it holds the id closed, so there is nothing to erase.
enum Begin {
    Held(Hold, Evidence),
    Gone,
}

#[derive(Default)]
struct Evidence {
    exists: bool,
    clean: bool,
    other: Option<String>,
    runners: BTreeSet<String>,
}

impl Evidence {
    fn owner(&mut self, request: &Request, runner: &str, harness: &str) -> Result<(), Refusal> {
        self.exists = true;
        if harness != request.harness {
            return Err(conflict(request, (runner, harness)));
        }
        if !runner.is_empty() {
            self.runners.insert(runner.to_owned());
            if self.runners.len() > 1 {
                return Err(conflict(request, &self.runners));
            }
        }
        Ok(())
    }

    fn preset(&mut self, clean: bool, origin: String) {
        self.clean |= clean;
        if !clean {
            self.other = Some(origin);
        }
    }

    fn approved(&self, request: &Request) -> Result<bool, Refusal> {
        if let Some(other) = &self.other {
            return Err(if self.clean {
                conflict(request, other)
            } else {
                not_a_session()
            });
        }
        if self.exists && !self.clean {
            return Err(not_a_session());
        }
        Ok(self.clean)
    }
}

impl<C: RunnerClient + Router> Module<C> {
    pub(crate) async fn erase_chat(&self, request: Request) -> Result<Value, Refusal> {
        for (field, value) in [("harness", &request.harness), ("session", &request.session)] {
            if value.trim().is_empty() {
                return Err(Refusal::invalid_params(field, format!("{field} is empty")));
            }
        }
        let module = self.clone();
        let (reply, answer) = oneshot::channel();
        // Keep the hold until a blocked worker really stops, even when the
        // caller's wait expires. Otherwise a retry could miss that worker:
        // retire removes it from the registry before waiting for it.
        tokio::spawn(async move {
            let result = module.erase_held(request, &reply).await;
            let _ = reply.send(result);
        });
        match tokio::time::timeout(WAIT, answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(unavailable("the erase task stopped")),
            Err(_) => Err(chat_live()),
        }
    }

    fn begin_erase(&self, request: &Request) -> Result<Begin, Refusal> {
        // Setup admits and queues its statement under the same lock.
        let setups = self.inner.set_up.lock().expect("setup sessions");
        let gate = self.journal().gate().clone();
        if !gate.try_hold_erasing(&request.session) {
            // A retire that deleted the chat holds its id closed for ever:
            // the chat is gone, so the erase answers absent instead of
            // answering chat_live, which would ask for a retry that can
            // never succeed. Every other holder still finishes on its
            // own — a retire still deciding or deleting, another erase,
            // a move's prepare — so the caller retries. A deleted id stays
            // deleted: only a deciding hold is ever released, and a delete
            // that keeps failing is parked as deleted too.
            if gate.retired(&request.session) == Some(Retired::Deleted) {
                return Ok(Begin::Gone);
            }
            return Err(chat_live());
        }
        let hold = Hold {
            gate,
            session: request.session.clone(),
        };
        let mut evidence = Evidence::default();
        for (key, setup) in setups
            .iter()
            .filter(|(key, _)| key.session == request.session)
        {
            evidence.owner(request, &key.runner, &key.harness)?;
            evidence.preset(
                setup.preset.clean_slate(),
                format!("live {key:?} ({})", setup.preset.as_str()),
            );
        }
        let workers = self.inner.workers.lock().expect("worker map");
        for key in workers.keys().filter(|key| key.session == request.session) {
            evidence.owner(request, &key.runner, &key.harness)?;
        }
        Ok(Begin::Held(hold, evidence))
    }

    async fn erase_held(
        &self,
        request: Request,
        reply: &oneshot::Sender<Result<Value, Refusal>>,
    ) -> Result<Value, Refusal> {
        let (_hold, mut evidence) = match self.begin_erase(&request)? {
            Begin::Gone => return Ok(json!({"erased": false, "reason": "absent"})),
            Begin::Held(hold, evidence) => (hold, evidence),
        };
        let host = self
            .retire_host()
            .ok_or_else(|| unavailable("no context store is open"))?;
        if host.frozen(&request.session) {
            return Err(chat_live());
        }
        match host.imports() {
            Imports::Read(imports) => {
                if let Some(holder) = imports.iter().find(|one| one.session == request.session) {
                    return Err(conflict(&request, &holder.harness));
                }
            }
            Imports::Busy | Imports::Unreadable(_) => return Err(chat_live()),
        }

        saved_evidence(&host, &request, &mut evidence)?;
        read_context_evidence(&host, &request, &mut evidence).await?;
        if !evidence.approved(&request)? {
            return Ok(json!({"erased": false, "reason": "absent"}));
        }
        if reply.is_closed() {
            return Err(chat_live());
        }
        // If a move or a retire has already admitted a writer, it must settle
        // first. The hold prevents new admissions while we drain this chat.
        host.stop(&request.session).await;
        if reply.is_closed() {
            return Err(chat_live());
        }
        // A worker might have checkpointed while it stopped. Enumerate the
        // saved rows again, both to check their preset and to erase them.
        let keys = saved_evidence(&host, &request, &mut evidence)?;
        read_context_evidence(&host, &request, &mut evidence).await?;
        evidence.approved(&request)?;
        let held = request.clone();
        retire::on_writer(&host, move |conn| {
            retire::delete::erase_quick_chat(conn, &held.session, held.harness)?;
            // Deleted text must not be left in the checkpointed WAL if the
            // store is idle. On a busy reader the normal checkpoint still runs.
            retire::wal::try_reset(conn)?;
            Ok(())
        })
        .await
        .map_err(unavailable)?;
        for (runner, harness) in keys {
            host.clear_sessions_db(&runner, &harness, &request.session)
                .map_err(unavailable)?;
            self.inner.app_read.forget_session(
                &SessionRef::new(runner, harness, request.session.clone()),
                crate::app_read::ForgetScope::Runner,
            );
        }
        host.reset_sessions_log().map_err(unavailable)?;
        Ok(json!({"erased": true}))
    }
}

fn saved_evidence(
    host: &retire::ModuleHost,
    request: &Request,
    evidence: &mut Evidence,
) -> Result<Vec<(String, String)>, Refusal> {
    let keys = host.holders(&request.session).map_err(unavailable)?;
    if let Some(store) = &host.store {
        for (runner, harness) in &keys {
            evidence.owner(request, runner, harness)?;
            let key = SessionRef::new(runner.clone(), harness.clone(), request.session.clone());
            if let Some(name) = store.load(&key).and_then(|state| state.preset) {
                evidence.preset(
                    Preset::parse(&name).is_some_and(Preset::clean_slate),
                    format!("saved {key:?} ({name})"),
                );
            }
        }
    }
    Ok(keys)
}

async fn read_context_evidence(
    host: &retire::ModuleHost,
    request: &Request,
    evidence: &mut Evidence,
) -> Result<(), Refusal> {
    let harnesses = retire::holders::context_harnesses(host, &request.session)
        .await
        .map_err(unavailable)?;
    let no_context_holder = harnesses.is_empty();
    let owned = request.clone();
    let (stamps, marker, indexed) = retire::on_writer(host, move |conn| {
        let read = || -> rusqlite::Result<_> {
            let marker = conn
                .query_row(
                    "SELECT is_subagent FROM session_meta WHERE session_id=?1 AND harness=?2",
                    rusqlite::params![owned.session, owned.harness],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?;
            let indexed: bool = if no_context_holder {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM message_history_fts WHERE session_id=?1)",
                    [&owned.session],
                    |row| row.get(0),
                )?
            } else {
                false
            };
            Ok((retire::rows::stamps(conn, &owned.session)?, marker, indexed))
        };
        read().map_err(|error| error.to_string())
    })
    .await
    .map_err(unavailable)?;
    for harness in harnesses {
        evidence.owner(request, "", &harness)?;
    }
    if !stamps.is_empty() {
        return Err(conflict(request, stamps));
    }
    if let Some(value) = marker {
        evidence.preset(
            value == Some(HistorySource::CleanSlate.column_value()),
            format!("session_meta kind {value:?}"),
        );
    }
    evidence.exists |= indexed;
    Ok(())
}

#[cfg(test)]
#[path = "chat_erase_tests.rs"]
mod tests;
