//! A paged inventory for the app that owns the chats. The erase uses the
//! same eligibility check under its hold, not an earlier page as authority.

use super::*;

#[cfg(test)]
#[path = "known_tests.rs"]
mod tests;

pub(super) type Proof = fn(&retire::ModuleHost, &Request) -> bool;

fn proved_personal(host: &retire::ModuleHost, request: &Request) -> bool {
    let owner = crate::route::PERSONAL_OWNER;
    let key = SessionRef::new(owner, &request.harness, &request.session);
    host.store
        .as_ref()
        .and_then(|store| store.read_state(&key).ok().flatten())
        .and_then(|state| state.chat_scope)
        .is_some_and(|scope| {
            scope.personal
                && matches!(scope.owner, subc_protocol::Principal::Reserved { module_id } if module_id == owner)
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KnownRequest {
    harness: String,
    after: Option<String>,
    limit: Option<usize>,
}

impl KnownRequest {
    pub(crate) fn for_harness(&self, harness: &str) -> bool {
        self.harness == harness
    }
}

impl Request {
    pub(crate) fn for_harness(&self, harness: &str) -> bool {
        self.harness == harness
    }
}

fn unreadable() -> Refusal {
    Refusal::new(
        "store_unavailable",
        "Magic Context could not read its chat inventory.",
        None,
    )
}

fn hidden_child(session: &str) -> bool {
    session
        .split_once(':')
        .is_some_and(|(first, _)| first == crate::dreamer::run::CHILD)
        || session
            .split(':')
            .any(|piece| piece == crate::summary::run::CHILD)
}

fn report_conflict(request: &Request) {
    static REPORTED: std::sync::LazyLock<Mutex<BTreeSet<(String, String)>>> =
        std::sync::LazyLock::new(Mutex::default);
    if REPORTED
        .lock()
        .expect("chat ownership reports")
        .insert((request.harness.clone(), request.session.clone()))
    {
        tracing::warn!(session = %request.session, harness = %request.harness,
            "ck-mc: a chat has both personal and Fonso ownership evidence");
    }
}

pub(super) async fn eligible(
    host: &retire::ModuleHost,
    request: &Request,
    evidence: &Evidence,
    proof: Proof,
) -> Result<bool, Refusal> {
    if !proof(host, request) {
        return Ok(false);
    }
    if evidence.fonso {
        report_conflict(request);
        return Ok(false);
    }
    if evidence.managed_setup || evidence.side || hidden_child(&request.session) {
        return Ok(false);
    }
    let Imports::Read(imports) = host.imports() else {
        return Err(unreadable());
    };
    if imports
        .iter()
        .any(|import| import.session == request.session && import.harness != request.harness)
    {
        return Ok(false);
    }
    if evidence.local_state
        || imports
            .iter()
            .any(|import| import.session == request.session)
    {
        return Ok(true);
    }
    // Some chat-owned rows have no harness field. Use their bare id only
    // after proving the requested harness owns the chat.
    let Request { harness, session } = request.clone();
    retire::on_writer(host, move |conn| {
        retire::holders::context_chat_ids(conn, &harness, "", Some(&session))
            .map(|ids| ids.contains(&session))
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| unreadable())
}

impl<C: RunnerClient + Router> Module<C> {
    pub(crate) async fn known_chats(&self, request: KnownRequest) -> Result<Value, Refusal> {
        self.known_for(request, proved_personal).await
    }

    pub(crate) async fn erase_personal_chat(&self, request: Request) -> Result<Value, Refusal> {
        self.erase_personal_for(request, proved_personal).await
    }

    async fn erase_personal_for(&self, request: Request, proof: Proof) -> Result<Value, Refusal> {
        request.validate()?;
        let host = self.retire_host().ok_or_else(unreadable)?;
        if !proof(&host, &request) {
            return Ok(json!({"erased": false, "reason":"absent"}));
        }
        self.erase_for(request, Some(proof)).await.map_err(|error| {
            if error.code == "store_unavailable" {
                unreadable()
            } else {
                error
            }
        })
    }

    async fn known_for(&self, request: KnownRequest, proof: Proof) -> Result<Value, Refusal> {
        let KnownRequest {
            harness,
            after,
            limit,
        } = request;
        if harness.trim().is_empty() {
            return Err(Refusal::invalid_params("harness", "harness is empty"));
        }
        let limit = limit.unwrap_or(500).min(500);
        if limit == 0 {
            return Err(Refusal::invalid_params("limit", "limit must be positive"));
        }
        let after = after.unwrap_or_default();
        let host = self.retire_host().ok_or_else(unreadable)?;
        let (held, position) = (harness.clone(), after.clone());
        let mut ids = retire::on_writer(&host, move |conn| {
            retire::holders::context_chat_ids(conn, &held, &position, None)
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|_| unreadable())?;
        if let Some(store) = &host.store {
            ids.extend(
                store
                    .known_chat_ids(&harness, &after)
                    .map_err(|_| unreadable())?,
            );
        }
        let Imports::Read(imports) = host.imports() else {
            return Err(unreadable());
        };
        ids.extend(
            imports
                .into_iter()
                .filter(|import| import.harness == harness && import.session > after)
                .map(|import| import.session),
        );
        {
            let setups = self.inner.set_up.lock().expect("setup sessions");
            let workers = self.inner.workers.lock().expect("worker map");
            ids.extend(
                setups
                    .keys()
                    .chain(workers.keys())
                    .filter(|key| key.harness == harness && key.session > after)
                    .map(|key| key.session.clone()),
            );
        }
        let mut sessions = Vec::new();
        for session in ids {
            let request = Request {
                harness: harness.clone(),
                session,
            };
            if !proof(&host, &request) {
                continue;
            }
            let visible = self.known_eligible(&host, &request, proof).await;
            match visible {
                Ok(true) => sessions.push(request.session),
                Ok(false) => continue,
                Err(error) if error.code == "not_a_session" => continue,
                Err(_) => return Err(unreadable()),
            }
            if sessions.len() > limit {
                break;
            }
        }
        let next = if sessions.len() > limit {
            sessions.pop();
            sessions.last().cloned()
        } else {
            None
        };
        Ok(json!({"schema":1,"sessions":sessions,"next":next}))
    }

    async fn known_eligible(
        &self,
        host: &retire::ModuleHost,
        request: &Request,
        proof: Proof,
    ) -> Result<bool, Refusal> {
        let mut evidence = {
            let setups = self.inner.set_up.lock().expect("setup sessions");
            self.live_erase_evidence(request, &setups)?
        };
        let earlier = earlier_names(host, &request.harness, &request.session)
            .await
            .map_err(unavailable)?;
        saved_evidence(host, request, &earlier, &mut evidence)?;
        read_context_evidence(host, request, &mut evidence, true).await?;
        eligible(host, request, &evidence, proof).await
    }
}
