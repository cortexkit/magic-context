//! Prefrontal calls this after its runner releases a quick chat or when
//! project removal deletes a worker or reader chat. The retire hold covers
//! the bare id because some archive tables omit harness.

use super::*;
use crate::agent_data::gate::{Gate, Retired};
use crate::agent_data::journal::Imports;
use crate::catalog::Preset;
use crate::preset::HistorySource;
use crate::retire::{self, rows, Host};
use cortexkit_role_compaction::wire::Refusal;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[path = "../app_window/known.rs"]
mod personal;
pub(crate) use personal::KnownRequest;

pub(crate) const METHOD: &str = "chat.erase";
/// The capability claim saying `chat.erase` accepts worker and reader chats,
/// not only quick-session chats. Claims use the daemon's `<name>/v<N>`
/// grammar: lowercase letters, digits and hyphens only.
pub(crate) const WORKERS_PROVIDES: &str = "magic-context-chat-erase-workers/v1";
const WAIT: Duration = Duration::from_secs(5);
/// The waits between the tries of [`Module::discard_erased_streams`].
const DISCARD_AGAIN_AFTER: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(600),
    Duration::from_secs(3600),
];

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    harness: String,
    session: String,
}

impl Request {
    fn validate(&self) -> Result<(), Refusal> {
        for (field, value) in [("harness", &self.harness), ("session", &self.session)] {
            if value.trim().is_empty() {
                return Err(Refusal::invalid_params(field, format!("{field} is empty")));
            }
        }
        Ok(())
    }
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
        "Magic Context cannot verify that this chat is eligible for chat.erase.",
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

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum ProjectChatFailureKind {
    RetireHoldsChat,
    Frozen,
    ImportBusy,
    ImportUnreadable,
    Store,
}

#[derive(Debug)]
pub(super) struct ProjectChatFailure {
    pub(super) kind: ProjectChatFailureKind,
    pub(super) detail: String,
}

impl ProjectChatFailure {
    fn new(kind: ProjectChatFailureKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    fn store(error: impl std::fmt::Display) -> Self {
        Self::new(ProjectChatFailureKind::Store, error.to_string())
    }
}

/// Taking the erase hold either holds the chat id with the live evidence
/// the erase then scans, or finds a retire's delete of the chat ended. That
/// delete removed the chat, or failed too often and was parked with part of
/// the chat still stored.
enum Begin {
    Held(Hold, Evidence),
    Closed,
}

#[derive(Default)]
struct Evidence {
    exists: bool,
    kind: Option<Kind>,
    other: Option<String>,
    runners: BTreeSet<String>,
    stamp: Option<rows::Stamp>,
    fonso: bool,
    side: bool,
    local_state: bool,
    managed_setup: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Preset(Preset),
    /// Archive metadata also marks plugin child chats as subagents. A marker
    /// can corroborate a worker or reader preset, but cannot prove one.
    Subagent,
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

    fn preset(&mut self, preset: Option<Preset>, origin: String) {
        self.side |= matches!(preset, Some(Preset::Worker | Preset::Reader));
        let kind = preset
            .filter(|preset| matches!(preset, Preset::Session | Preset::Worker | Preset::Reader))
            .map(Kind::Preset);
        self.record(kind, origin);
    }

    fn record(&mut self, kind: Option<Kind>, origin: String) {
        match (self.kind, kind) {
            (_, None) => self.other = Some(origin),
            (None, _)
            | (Some(Kind::Subagent), Some(Kind::Preset(Preset::Worker | Preset::Reader))) => {
                self.kind = kind;
            }
            (Some(Kind::Preset(Preset::Worker | Preset::Reader)), Some(Kind::Subagent)) => {}
            (known, new) if known == new => {}
            _ => self.other = Some(origin),
        }
    }

    fn record_stamps(
        &mut self,
        request: &Request,
        mut stamps: Vec<rows::Stamp>,
    ) -> Result<(), Refusal> {
        if stamps.is_empty() && self.stamp.is_none() {
            return Ok(());
        }
        if let [stamp] = stamps.as_slice() {
            if matches!(
                self.kind,
                Some(Kind::Preset(Preset::Worker | Preset::Reader))
            ) && stamp.role == rows::Role::Delegated.as_str()
                && stamp.harness == request.harness
                && self.runners.contains(&stamp.runner)
                && self.stamp.as_ref().is_none_or(|first| first == stamp)
            {
                self.stamp = stamps.pop();
                return Ok(());
            }
        }
        Err(conflict(request, stamps))
    }

    fn approved(&self, request: &Request) -> Result<bool, Refusal> {
        let erasable = matches!(self.kind, Some(Kind::Preset(_)));
        if let Some(other) = &self.other {
            return Err(if erasable {
                conflict(request, other)
            } else {
                not_a_session()
            });
        }
        if self.exists && !erasable {
            return Err(not_a_session());
        }
        Ok(erasable)
    }
}

impl<C: RunnerClient + Router> Module<C> {
    pub(super) async fn erase_reviewed_project_chats<'a>(
        &self,
        db: &crate::context_db::ContextDb,
        approved: impl Into<crate::app_read::project_removal::local::Removal<'a>>,
        computer: &str,
    ) -> Result<(), Vec<ProjectChatFailure>> {
        use crate::app_read::project_removal::local::{
            count_added_chats, forget_imports, reviewed_chats, ChatRevision, Removal,
        };
        use ProjectChatFailureKind as Failure;

        let approved = approved.into();
        let group_error = |error: String| vec![ProjectChatFailure::store(error)];
        let Some(chats) = reviewed_chats(db, approved, computer)
            .map_err(|error| group_error(error.to_string()))?
        else {
            return Ok(());
        };
        let host = self
            .retire_host()
            .ok_or_else(|| group_error("no context store is open".into()))?;
        let gate = self.journal().gate().clone();
        let mut failures = Vec::new();
        let mut finished = false;
        let reviewed = chats
            .iter()
            .map(|chat| (chat.harness.clone(), chat.session_id.clone()))
            .collect();
        for chat in chats {
            let session = chat.session_id.clone();
            let harness = chat.harness.clone();
            let removal = approved.id.to_owned();
            let progress = match db
                .with_connection(|conn| project_chat_progress(conn, &removal, &session, computer))
            {
                Ok(progress) => progress,
                Err(error) => {
                    failures.push(ProjectChatFailure::store(error));
                    continue;
                }
            };
            if matches!(progress.as_deref(), Some("done" | "kept")) {
                continue;
            }
            let started = progress.as_deref() == Some("started");
            if !started {
                // Setup checks this gate and queues work under the same lock.
                let held = {
                    let _setups = self.inner.set_up.lock().expect("setup sessions");
                    gate.try_hold_erasing(&session)
                };
                if !held {
                    if gate.retired(&session) == Some(Retired::Deleted) {
                        // Retire also closes the gate when it parks a failing
                        // delete. Only an inventory with no chat content left
                        // (identity evidence aside) proves the chat is gone.
                        let sessions = host.store.as_ref().map(|store| store.path.clone());
                        let project = approved.project.to_owned();
                        let issuer = computer.to_owned();
                        let result = retire::on_writer(&host, move |conn| {
                            use rusqlite::{Connection, OpenFlags, TransactionBehavior};
                            let mut check = || -> rusqlite::Result<bool> {
                                let sessions = sessions
                                    .as_ref()
                                    .map(|path| {
                                        Connection::open_with_flags(
                                            path,
                                            OpenFlags::SQLITE_OPEN_READ_ONLY,
                                        )
                                    })
                                    .transpose()?;
                                let tx =
                                    conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                                let gone = matches!(
                                    chat.unchanged(&tx, sessions.as_ref(), &project)?,
                                    ChatRevision::Gone
                                );
                                if gone {
                                    set_project_chat_progress(
                                        &tx, &removal, &issuer, &session, "done",
                                    )?;
                                }
                                tx.commit()?;
                                Ok(gone)
                            };
                            check().map_err(|error| error.to_string())
                        })
                        .await;
                        match result {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(error) => {
                                failures.push(ProjectChatFailure::store(error));
                                continue;
                            }
                        }
                    }
                    failures.push(ProjectChatFailure::new(
                        Failure::RetireHoldsChat,
                        "retire_holds_chat: a retire or move still holds a reviewed chat",
                    ));
                    continue;
                }
            }
            let result = async {
                let earlier = earlier_names(&host, &harness, &session).await.map_err(ProjectChatFailure::store)?;
                if !started {
                    if host.frozen(&session) {
                        return Err(ProjectChatFailure::new(Failure::Frozen, "a move froze a reviewed chat"));
                    }
                    // `frozen` covers a running import. The journal keeps every
                    // finished one for good, so a listed chat may be erased.
                    match host.imports() {
                        Imports::Read(_) => {}
                        Imports::Busy => return Err(ProjectChatFailure::new(Failure::ImportBusy, "the import journal is busy")),
                        Imports::Unreadable(error) => return Err(ProjectChatFailure::new(Failure::ImportUnreadable, error)),
                    }
                    host.stop(&session).await;
                    let mut holders = host.holders(&session).map_err(ProjectChatFailure::store)?;
                    holders.retain(|(_, held)| !is_earlier(&earlier, held, &session));
                    let harnesses = retire::holders::context_harnesses(&host, &session).await.map_err(ProjectChatFailure::store)?;
                    let unique = harnesses.iter().all(|one| *one == chat.harness)
                        && holders.iter().all(|(runner, harness)| {
                            *harness == chat.harness && chat.runner.as_ref().is_none_or(|reviewed| reviewed == runner)
                        })
                        && holders.iter().map(|(runner, _)| runner).collect::<BTreeSet<_>>().len() <= 1;
                    let sessions = host.store.as_ref().map(|store| store.path.clone());
                    let (project, removal) = (approved.project.to_owned(), removal.clone());
                    let issuer = computer.to_owned();
                    let selected_session = session.clone();
                    let matched = retire::on_writer(&host, move |conn| {
                        use rusqlite::{Connection, OpenFlags, TransactionBehavior};
                        let mut decide = || -> rusqlite::Result<bool> {
                            let epoch = rows::plan_epoch(conn)?;
                            let sessions = sessions.as_ref().map(|path| Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)).transpose()?;
                            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                            if rows::plan_epoch(&tx)? != epoch || !rows::unfinished_plans(&tx, &selected_session)?.is_empty()
                                || retire::move_records::MoveRecords::read(&tx)?.unfinished_keys(&selected_session).next().is_some()
                                || retire::move_records::source_is_applying(&tx, &selected_session, [chat.harness.as_str()])?
                            {
                                return Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None));
                            }
                            let state = if unique {
                                match chat.unchanged(&tx, sessions.as_ref(), &project)? {
                                    ChatRevision::Gone => "done",
                                    ChatRevision::Matches => "started",
                                    ChatRevision::Changed => "kept",
                                }
                            } else {
                                "kept"
                            };
                            // Keep the revision check and the durable erase hold
                            // in the same transaction so no writer can split them.
                            set_project_chat_progress(&tx, &removal, &issuer, &selected_session, state)?;
                            tx.commit()?;
                            Ok(state == "started")
                        };
                        decide().map_err(|error| error.to_string())
                    }).await.map_err(ProjectChatFailure::store)?;
                    if !matched {
                        return Ok(());
                    }
                }
                let holders = host.holders(&session).map_err(ProjectChatFailure::store)?;
                // While the chat's rows and move records still prove what is
                // to be erased, so that a failure here is tried again.
                let names = all_names(&harness, &session, &earlier);
                let streams = retire::erased_streams(&host, &session, &names);
                retire::on_writer(&host, move |conn| {
                    rows::record_erased_streams(conn, &streams).map_err(|error| error.to_string())
                }).await.map_err(ProjectChatFailure::store)?;
                host.remove_kept_files(None, &session).map_err(ProjectChatFailure::store)?;
                retire::clear_earlier_names(&host, &earlier).map_err(ProjectChatFailure::store)?;
                let erased_session = session.clone();
                retire::on_writer(&host, move |conn| {
                    retire::delete::erase_project_chat(conn, &erased_session, harness)?;
                    retire::wal::try_reset(conn)?;
                    Ok(())
                }).await.map_err(ProjectChatFailure::store)?;
                for (runner, harness) in holders {
                    host.clear_sessions_db(&runner, &harness, &session).map_err(ProjectChatFailure::store)?;
                    self.inner.app_read.forget_session(
                        &SessionRef::new(runner, harness, session.clone()),
                        crate::app_read::ForgetScope::Runner,
                    );
                }
                host.reset_sessions_log().map_err(ProjectChatFailure::store)?;
                db.with_connection(|conn| conn.execute(
                    "UPDATE project_removal_chats SET state = 'done' WHERE removal_id = ?1 AND session = ?2 AND computer = ?3 AND state = 'started'",
                    rusqlite::params![removal, session, computer],
                )).map_err(ProjectChatFailure::store)?;
                Ok(())
            }.await;
            if result.is_ok()
                || db
                    .with_connection(|conn| {
                        project_chat_progress(conn, &removal, &session, computer)
                    })
                    .is_ok_and(|state| state.as_deref() != Some("started"))
            {
                gate.release_erasing(&session);
            }
            match result {
                Ok(()) => finished = true,
                Err(error) => failures.push(error),
            }
        }
        if finished {
            self.discard_erased_streams();
        }
        if !failures.is_empty() {
            return Err(failures);
        }
        let (id, project) = (approved.id.to_owned(), approved.project.to_owned());
        let computer = computer.to_owned();
        let sessions = host.store.as_ref().map(|store| store.path.clone());
        retire::on_writer(&host, move |conn| {
            let added = count_added_chats(conn, sessions.as_deref(), &project, &reviewed)
                .map_err(|error| error.to_string())?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| error.to_string())?;
            let ended = tx.execute(
                "UPDATE project_removal_groups SET state = 'done', work_json = NULL,
                    deleted = (SELECT count(*) FROM project_removal_chats WHERE removal_id = ?1 AND computer = ?2 AND state = 'done'),
                    kept_changed = ?3 + (SELECT count(*) FROM project_removal_chats WHERE removal_id = ?1 AND computer = ?2 AND state = 'kept')
                 WHERE removal_id = ?1 AND computer = ?2 AND group_id = 'chats' AND scope = 'this_computer' AND state = 'deleting'",
                rusqlite::params![id, computer, added as i64],
            ).map_err(|error| error.to_string())?;
            if ended > 0 {
                forget_imports(&tx, Removal { id: &id, project: &project }, &computer)
                    .map_err(|error| error.to_string())?;
                crate::app_read::project_removal::local::release_project_side_chats(&tx, &project)
                    .map_err(|error| error.to_string())?;
            }
            tx.commit().map_err(|error| error.to_string())
        }).await.map_err(group_error)
    }

    pub(crate) async fn erase_chat(&self, request: Request) -> Result<Value, Refusal> {
        self.erase_for(request, None).await
    }

    async fn erase_for(
        &self,
        request: Request,
        personal: Option<personal::Proof>,
    ) -> Result<Value, Refusal> {
        request.validate()?;
        let module = self.clone();
        let (reply, answer) = oneshot::channel();
        // Keep the hold until a blocked worker really stops, even when the
        // caller's wait expires. Otherwise a retry could miss that worker:
        // retire removes it from the registry before waiting for it.
        tokio::spawn(async move {
            let result = module.erase_held(request, personal, &reply).await;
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
            // A retire that ended closed the chat id for ever: chat_live
            // would promise that a holder still finishes, and none does.
            // Every other holder does finish on its own (a retire still
            // deciding or deleting, another erase, a move's prepare), so
            // the caller retries.
            if gate.retired(&request.session) == Some(Retired::Deleted) {
                return Ok(Begin::Closed);
            }
            return Err(chat_live());
        }
        let hold = Hold {
            gate,
            session: request.session.clone(),
        };
        let evidence = self.live_erase_evidence(request, &setups)?;
        Ok(Begin::Held(hold, evidence))
    }

    fn live_erase_evidence(
        &self,
        request: &Request,
        setups: &HashMap<SessionRef, SetUp>,
    ) -> Result<Evidence, Refusal> {
        let mut evidence = Evidence::default();
        for (key, setup) in setups
            .iter()
            .filter(|(key, _)| key.session == request.session)
        {
            evidence.owner(request, &key.runner, &key.harness)?;
            evidence.local_state = true;
            evidence.managed_setup |= !setup.personal;
            evidence.preset(
                Some(setup.preset),
                format!("live {key:?} ({})", setup.preset.as_str()),
            );
        }
        let workers = self.inner.workers.lock().expect("worker map");
        for key in workers.keys().filter(|key| key.session == request.session) {
            evidence.owner(request, &key.runner, &key.harness)?;
            evidence.local_state = true;
        }
        Ok(evidence)
    }

    /// Answer the erase of a chat whose id a retire closed, from what the
    /// stores hold. A retire that parked its delete closed the id too, with
    /// part of the chat still stored, so that delete is tried once more.
    async fn erase_closed(&self, request: &Request) -> Result<Value, Refusal> {
        let retire = self
            .retire()
            .ok_or_else(|| unavailable("no context store is open"))?;
        let mut left = left_of(&retire.host, request).await?;
        let mut retried = false;
        if left == Left::Parked {
            retried = retire.retry_parked(&request.session).await;
            left = left_of(&retire.host, request).await?;
        }
        match left {
            Left::Nothing if retried => {
                // As after any erase: deleted text must not stay in a log.
                let _ = retire::on_writer(&retire.host, |conn| retire::wal::try_reset(conn)).await;
                let _ = retire.host.reset_sessions_log();
                Ok(json!({"erased": true}))
            }
            Left::Nothing => Ok(json!({"erased": false, "reason": "absent"})),
            // Another caller's try is still running.
            Left::Deleting => Err(chat_live()),
            Left::Parked | Left::Content => Err(unavailable(
                "its deletion failed, and part of it may still be stored here",
            )),
        }
    }

    async fn erase_held(
        &self,
        request: Request,
        personal: Option<personal::Proof>,
        reply: &oneshot::Sender<Result<Value, Refusal>>,
    ) -> Result<Value, Refusal> {
        let absent = || Ok(json!({"erased": false, "reason": "absent"}));
        let (_hold, mut evidence) = match self.begin_erase(&request)? {
            Begin::Closed if personal.is_some() => return absent(),
            Begin::Closed => return self.erase_closed(&request).await,
            Begin::Held(hold, evidence) => (hold, evidence),
        };
        let host = self
            .retire_host()
            .ok_or_else(|| unavailable("no context store is open"))?;
        if host.frozen(&request.session) {
            return Err(chat_live());
        }
        // `frozen` covers a running import. The journal keeps every finished
        // one for good, so a listed chat may be erased.
        match host.imports() {
            Imports::Read(_) => {}
            Imports::Busy | Imports::Unreadable(_) => return Err(chat_live()),
        }

        let earlier = earlier_names(&host, &request.harness, &request.session)
            .await
            .map_err(unavailable)?;
        saved_evidence(&host, &request, &earlier, &mut evidence)?;
        read_context_evidence(&host, &request, &mut evidence, personal.is_some()).await?;
        if !eligible(&host, &request, &evidence, personal).await? {
            return absent();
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
        let keys = saved_evidence(&host, &request, &earlier, &mut evidence)?;
        read_context_evidence(&host, &request, &mut evidence, personal.is_some()).await?;
        if !eligible(&host, &request, &evidence, personal).await? {
            return absent();
        }
        // While the chat's rows and move records still prove what is to be
        // erased, so that a failure here is tried again.
        host.remove_kept_files(None, &request.session)
            .map_err(unavailable)?;
        retire::clear_earlier_names(&host, &earlier).map_err(unavailable)?;
        let held = request.clone();
        let names = all_names(&request.harness, &request.session, &earlier);
        let streams = retire::erased_streams(&host, &request.session, &names);
        let had_streams = !streams.is_empty();
        retire::on_writer(&host, move |conn| {
            rows::record_erased_streams(conn, &streams).map_err(|error| error.to_string())?;
            retire::delete::erase_chat(conn, &held.session, held.harness, evidence.stamp.as_ref())?;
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
        if had_streams {
            self.discard_erased_streams();
        }
        Ok(json!({"erased": true}))
    }

    /// Ask Engram in the background for the discards an erase left due. The
    /// first try may find the chat's stream still held, so there are a few
    /// more; what is due after them waits for the retire's next round.
    fn discard_erased_streams(&self) {
        let Some(retire) = self.retire() else {
            return;
        };
        tokio::spawn(async move {
            for wait in DISCARD_AGAIN_AFTER {
                if !retire.discard_pending().await {
                    return;
                }
                tokio::time::sleep(wait).await;
            }
            retire.discard_pending().await;
        });
    }
}

async fn eligible(
    host: &retire::ModuleHost,
    request: &Request,
    evidence: &Evidence,
    proof: Option<personal::Proof>,
) -> Result<bool, Refusal> {
    if let Some(proof) = proof {
        personal::eligible(host, request, evidence, proof).await
    } else {
        evidence.approved(request)
    }
}

/// The chat's present name and the ones it had before, as
/// `(harness, session)`.
fn all_names(harness: &str, session: &str, earlier: &[(String, String)]) -> Vec<(String, String)> {
    std::iter::once((harness.to_owned(), session.to_owned()))
        .chain(earlier.iter().cloned())
        .collect()
}

/// What a closed chat id still has in the stores.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Left {
    /// The retire deleted the chat and no content of it is left.
    Nothing,
    /// A delete of the chat is running.
    Deleting,
    /// The retire gave up on the delete.
    Parked,
    /// Content is left that no delete is known to be taking away.
    Content,
}

async fn left_of(host: &retire::ModuleHost, request: &Request) -> Result<Left, Refusal> {
    let request = request.clone();
    let sessions = host.store.as_ref().map(|store| store.path.clone());
    retire::on_writer(host, move |conn| {
        let look = || -> rusqlite::Result<Left> {
            let state = rows::decided(conn, &request.session)?.map(|(state, _)| state);
            Ok(match state.as_deref() {
                Some("deleting") => Left::Deleting,
                Some("parked") => Left::Parked,
                _ if crate::app_read::project_removal::local::chat_gone(
                    conn,
                    sessions.as_deref(),
                    &request.harness,
                    &request.session,
                )? =>
                {
                    Left::Nothing
                }
                _ => Left::Content,
            })
        };
        look().map_err(|error| error.to_string())
    })
    .await
    .map_err(unavailable)
}

fn set_project_chat_progress(
    conn: &rusqlite::Connection,
    removal: &str,
    computer: &str,
    session: &str,
    state: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO project_removal_chats (removal_id, computer, session, state) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![removal, computer, session, state],
    )?;
    Ok(())
}

fn project_chat_progress(
    conn: &rusqlite::Connection,
    removal: &str,
    session: &str,
    computer: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT state FROM project_removal_chats WHERE removal_id = ?1 AND session = ?2 AND computer = ?3",
        rusqlite::params![removal, session, computer],
        |row| row.get(0),
    )
    .optional()
}

async fn earlier_names(
    host: &retire::ModuleHost,
    harness: &str,
    session: &str,
) -> Result<Vec<(String, String)>, String> {
    let (harness, session) = (harness.to_owned(), session.to_owned());
    retire::on_writer(host, move |conn| {
        retire::move_records::earlier_names(conn, &harness, &session)
            .map_err(|error| error.to_string())
    })
    .await
}

/// A move to another harness can keep the session id. The state it left
/// under the old harness is then not another holder of the id.
fn is_earlier(earlier: &[(String, String)], harness: &str, session: &str) -> bool {
    earlier
        .iter()
        .any(|(left, id)| left == harness && id == session)
}

fn saved_evidence(
    host: &retire::ModuleHost,
    request: &Request,
    earlier: &[(String, String)],
    evidence: &mut Evidence,
) -> Result<Vec<(String, String)>, Refusal> {
    let mut keys = host.holders(&request.session).map_err(unavailable)?;
    keys.retain(|(_, held)| !is_earlier(earlier, held, &request.session));
    evidence.local_state |= !keys.is_empty();
    if let Some(store) = &host.store {
        for (runner, harness) in &keys {
            evidence.owner(request, runner, harness)?;
            let key = SessionRef::new(runner.clone(), harness.clone(), request.session.clone());
            if let Some(state) = store.peek_state(&key).map_err(unavailable)? {
                evidence.fonso |= state
                    .setup_scope
                    .as_ref()
                    .is_some_and(|scope| scope.agent_id.is_some());
                if let Some(name) = state.preset {
                    evidence.preset(Preset::parse(&name), format!("saved {key:?} ({name})"));
                }
            }
        }
    }
    Ok(keys)
}

async fn read_context_evidence(
    host: &retire::ModuleHost,
    request: &Request,
    evidence: &mut Evidence,
    personal: bool,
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
            let indexed = index_ownership(conn, &owned.session, no_context_holder)?;
            Ok((
                rows::Stamp::read_all(conn, &owned.session)?,
                marker,
                indexed,
            ))
        };
        read().map_err(|error| error.to_string())
    })
    .await
    .map_err(unavailable)?;
    for harness in harnesses {
        evidence.owner(request, "", &harness)?;
    }
    if let Some(value) = marker {
        let kind = match value {
            Some(value) if value == HistorySource::CleanSlate.column_value() => {
                Some(Kind::Preset(Preset::Session))
            }
            Some(value) if value == HistorySource::Subagent.column_value() => Some(Kind::Subagent),
            _ => None,
        };
        evidence.side |= kind == Some(Kind::Subagent);
        evidence.record(kind, format!("session_meta kind {value:?}"));
    }
    if personal {
        evidence.fonso |= !stamps.is_empty();
    } else {
        evidence.record_stamps(request, stamps)?;
    }
    evidence.exists |= indexed;
    Ok(())
}

fn index_ownership(
    conn: &rusqlite::Connection,
    session: &str,
    no_context_holder: bool,
) -> rusqlite::Result<bool> {
    if no_context_holder {
        for id in crate::storage_name::ids_of_chat(conn, session)? {
            if crate::move_batches::message_rows_exist(conn, &id)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
#[path = "chat_erase_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "chat_erase_discard_tests.rs"]
mod discard_tests;
