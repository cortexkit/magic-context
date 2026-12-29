//! A fork can enroll only from a shared prefix attested by its runner.

use super::*;
use cortexkit_role_compaction::{
    read::{Detail, ReadRequest, Select},
    setup::ForkedFrom,
    view::{EditOp, InsertAt},
};
use std::collections::BTreeMap;

pub(super) enum Error {
    New(&'static str),
    Wait(String),
}

pub(super) struct Waiting {
    pub route: Box<Route>,
    pub request: SetupRequest,
    pub features: crate::preset::Features,
    pub seen: Arc<AtomicBool>,
    since: tokio::time::Instant,
    pub next: tokio::time::Instant,
    delay: Duration,
}

impl Waiting {
    pub(super) fn again(
        prior: Option<Self>,
        route: Box<Route>,
        request: SetupRequest,
        features: crate::preset::Features,
        seen: Arc<AtomicBool>,
    ) -> Self {
        let now = tokio::time::Instant::now();
        let (since, delay) = prior.map_or((now, Duration::from_secs(1)), |old| {
            (old.since, (old.delay * 2).min(Duration::from_secs(60)))
        });
        Self {
            route,
            request,
            features,
            seen,
            since,
            next: now + delay,
            delay,
        }
    }

    pub(super) fn expired(&self) -> bool {
        self.since.elapsed() >= Duration::from_secs(3600)
    }

    pub(super) fn job(&self) -> Job {
        Job::Setup(
            self.route.clone(),
            self.request.clone(),
            self.features,
            crate::management::Management::Managed,
            Arc::clone(&self.seen),
            None,
        )
    }
}

pub(super) async fn copy<C: RunnerClient>(
    inner: &Inner<C>,
    route: &Route,
    fork: &ForkedFrom,
) -> Result<crate::store::Durable, Error> {
    let key = &route.session;
    let Some((db, store)) = inner.db.as_ref().zip(inner.store.as_ref()) else {
        return Err(Error::New("both stores are required"));
    };
    let origin = SessionRef::new(&key.runner, &fork.harness, &fork.session);
    if origin == *key || (origin.harness == key.harness && origin.session == key.session) {
        return Err(Error::New("the origin names the destination"));
    }
    if inner.journal.gate().check(&origin).is_err() {
        return Err(Error::Wait("the origin is held by a move".into()));
    }
    if db
        .with_connection(|conn| fork_rows::owns_rows(conn, key))
        .map_err(Error::Wait)?
    {
        return Err(Error::New("the fork already owns rows"));
    }
    let Some(saved) = store
        .read_state(&origin)
        .map_err(|e| Error::Wait(e.to_string()))?
    else {
        return Err(Error::New("the provider holds no origin under this runner"));
    };
    // A copy would carry a person's own chat to the agents, or theirs to the
    // person's app and sign-in.
    let saved_personal = saved
        .chat_scope
        .as_ref()
        .is_some_and(|scope| scope.personal);
    if route.personal() != saved_personal {
        return Err(Error::New(
            "a fork can't cross between personal and managed chats",
        ));
    }
    // Two chats without a project share everything, too: their heads hold
    // nothing of a project.
    let same_project = saved.setup_scope.as_ref().is_some_and(|scope| {
        scope.project.as_ref().map(|project| &project.id)
            == route.project.as_ref().map(|project| &project.id)
    });
    let ordinal = fork.through.ordinal;
    let Some(previous) = ordinal.checked_sub(1) else {
        return Err(Error::New("the shared boundary has no entry"));
    };
    if !boundary_holds(inner.client.as_ref(), &origin, previous, fork).await? {
        return Err(Error::New(
            "the origin's entry at the shared boundary does not match",
        ));
    }
    let from = read_prefix(inner.client.as_ref(), &origin, ordinal).await?;
    let to = read_prefix(inner.client.as_ref(), key, ordinal).await?;
    if from.get(&ordinal) != Some(&fork.origin_mid) || to.get(&ordinal) != Some(&fork.through.mid) {
        return Err(Error::New("the shared boundary changed during the read"));
    }
    let mids: BTreeMap<_, _> = from
        .into_iter()
        .zip(to)
        .map(|((ord, from), (_, to))| (ord, (from, to)))
        .collect();
    let applied = inner
        .client
        .applied_view(&origin)
        .await
        .map_err(read_error)?;
    let view = applied.view.as_ref().filter(|view| {
        applied
            .applied_by
            .as_deref()
            .is_none_or(|id| id == crate::MODULE_ID)
            && view.verify()
    });
    let rows = db
        .with_connection(|conn| {
            fork_rows::Rows::read(conn, &origin, key, ordinal, &mids, same_project)
        })
        .map_err(Error::Wait)?;
    // The rows say nothing about when the transcript they summarize was read.
    if !boundary_holds(inner.client.as_ref(), &origin, previous, fork).await? {
        return Err(Error::New(
            "the origin changed before the shared boundary during the copy",
        ));
    }
    let mut state = prepare_state(
        saved,
        view,
        &mids,
        ordinal,
        &rows.summary_sequences(),
        rows.summarized_through(),
        same_project,
    );
    if route.personal() {
        state.chat_scope = route.chat_scope.as_deref().cloned();
    }
    let longest_write = rows.write(db, key).map_err(Error::Wait)?;
    // A restart before this save leaves only the marked rows. The next
    // Setup deletes and recopies them, never restoring them as a new chat.
    store.save(key, &state).map_err(Error::Wait)?;
    if let Err(error) = fork_rows::clean(db, key, true) {
        tracing::debug!(session = %key.session, %error, "ck-mc: the saved fork has a copy marker left to clear");
    }
    tracing::debug!(session = %key.session, write_ms = %longest_write.as_millis(), "ck-mc: copied the fork's shared prefix");
    Ok(state)
}

fn read_error(error: crate::client::ClientError) -> Error {
    match error.code.as_deref() {
        Some("unknown_session" | "session_not_found") => {
            Error::New("the runner no longer holds the origin")
        }
        _ => Error::Wait(error.to_string()),
    }
}

/// Whether the origin still holds the message the fork shares with it last.
async fn boundary_holds<C: RunnerClient>(
    client: &C,
    origin: &SessionRef,
    previous: u64,
    fork: &ForkedFrom,
) -> Result<bool, Error> {
    let page = read_page(client, origin, previous, 1).await?;
    Ok(page
        .entries
        .first()
        .is_some_and(|entry| entry.ordinal == previous + 1 && entry.mid == fork.origin_mid))
}

async fn read_page<C: RunnerClient>(
    client: &C,
    key: &SessionRef,
    after: u64,
    limit: u64,
) -> Result<cortexkit_role_compaction::read::ReadPage, Error> {
    client
        .read(
            key,
            ReadRequest::new(
                Select::After {
                    after_ordinal: (after != 0).then_some(after),
                    limit: Some(limit),
                },
                Detail::Compact,
            ),
        )
        .await
        .map_err(read_error)
}

async fn read_prefix<C: RunnerClient>(
    client: &C,
    key: &SessionRef,
    through: u64,
) -> Result<BTreeMap<u64, String>, Error> {
    let mut mids = BTreeMap::new();
    let mut after = 0;
    while after < through {
        let page = read_page(client, key, after, (through - after).min(512)).await?;
        if page.entries.is_empty() {
            return Err(Error::New(
                "the shared transcript no longer reaches its boundary",
            ));
        }
        for entry in page.entries {
            if entry.ordinal != after + 1 {
                return Err(Error::Wait(
                    "the runner did not return a contiguous shared prefix".into(),
                ));
            }
            mids.insert(entry.ordinal, entry.mid);
            after = entry.ordinal;
            if after == through {
                break;
            }
        }
    }
    Ok(mids)
}

fn prepare_state(
    saved: crate::store::Durable,
    view: Option<&View>,
    mids: &BTreeMap<u64, (String, String)>,
    through: u64,
    sequences: &std::collections::BTreeSet<i64>,
    summarized_through: Option<u64>,
    same_project: bool,
) -> crate::store::Durable {
    let mapped: HashMap<_, _> = mids
        .values()
        .map(|(from, to)| (from.as_str(), to.as_str()))
        .collect();
    let cut = view.and_then(|view| {
        view.edits.iter().find_map(|edit| match &edit.op {
            EditOp::Cut { through } => Some(through.as_str()),
            _ => None,
        })
    });
    let prior = view.and_then(|view| {
        saved
            .unconfirmed
            .iter()
            .find(|offer| offer.view.version > view.version)
    });
    let (baseline, recorded_cut) = match prior {
        Some(offer) => (offer.fork_prior_baseline(), offer.move_prior_cut()),
        None => (saved.baseline.as_ref(), saved.cut),
    };
    // The origin view's inserted history head includes project documents
    // and memories. Reuse those bytes only when the project ID matches.
    let frozen = same_project
        && view.is_some()
        && cut.is_none_or(|mid| mapped.contains_key(mid))
        && recorded_cut.is_none_or(|cut| cut <= through)
        && baseline.is_none_or(|base| {
            (base.through_sequence == 0 || sequences.contains(&base.through_sequence))
                && base.summary_items.iter().all(|item| {
                    item.compartment_id
                        .parse::<i64>()
                        .is_ok_and(|seq| sequences.contains(&seq))
                })
                && base
                    .printed_stretches
                    .iter()
                    .all(|stretch| stretch.last_message as u64 <= through)
        });
    let mut ops = Vec::new();
    for edit in view.iter().flat_map(|view| &view.edits) {
        let mut op = edit.op.clone();
        let mid = match &mut op {
            EditOp::Replace { mid, .. } | EditOp::Drop { mid, .. } => mid,
            EditOp::Insert {
                at: InsertAt::Before(mid),
                ..
            } if same_project => mid,
            EditOp::Cut { through } if frozen => through,
            EditOp::Insert {
                at: InsertAt::Start,
                ..
            } if frozen => {
                ops.push(op);
                continue;
            }
            _ => continue,
        };
        if let Some(to) = mapped.get(mid.as_str()) {
            *mid = (*to).to_owned();
            ops.push(op);
        }
    }
    let queued = saved
        .queued
        .iter()
        .chain(
            saved
                .unconfirmed
                .iter()
                .filter(|offer| view.is_none_or(|applied| offer.view.version > applied.version))
                .flat_map(|pending| pending.move_unapplied_drops()),
        )
        .filter_map(|(mid, part)| Some((mapped.get(mid.as_str())?.to_string(), part.clone())))
        .collect();
    let mut state = crate::store::Durable {
        queued,
        baseline: baseline.filter(|_| frozen).cloned(),
        ..Default::default()
    };
    let cut = if frozen {
        cut.and_then(|mid| {
            mids.iter()
                .find_map(|(&ordinal, (from, _))| (from == mid).then_some(ordinal))
        })
    } else {
        summarized_through
    };
    crate::session::PreparedView {
        frozen,
        ops,
        tries: 0,
    }
    .save_for(&mut state, cut);
    state
}

#[cfg(test)]
#[path = "fork_tests.rs"]
mod tests;
